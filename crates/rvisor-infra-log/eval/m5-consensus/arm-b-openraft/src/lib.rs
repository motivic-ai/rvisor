#![forbid(unsafe_code)]

//! Arm B: OpenRaft (`openraft` v0.10.1 + `tokio`) adapter benchmarked on the
//! exact same 256B `JobCreateRequest` workload, `WalFile`, and `ShardStateMachine`.

pub mod cluster;
pub mod network;
pub mod storage;

use std::fmt;

use openraft::BasicNode;
use serde::{Deserialize, Serialize};
use spike_common::ItemOutcome;

/// Raft log payload wrapping packed 256-byte `JobCreateRequest` records.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchRequest {
    pub payload: Vec<u8>,
    pub collect_items: bool,
}

impl fmt::Display for BatchRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BatchRequest({}B)", self.payload.len())
    }
}

/// Compact serializable mirror of `BatchApplyOutcome` for OpenRaft's `AppDataResponse`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BatchResponse {
    pub log_index: u64,
    pub leader_term: u64,
    pub created_count: u32,
    pub deduped_count: u32,
    pub expired_count: u32,
    /// Compact `(kind, shard, sequence)`: 0=Created, 1=Deduped, 2=Expired, 3=Resumed.
    pub items: Vec<(u8, u16, u64)>,
}

impl BatchResponse {
    pub fn from_items(
        log_index: u64,
        leader_term: u64,
        created_count: u32,
        deduped_count: u32,
        expired_count: u32,
        items: &[ItemOutcome],
    ) -> Self {
        let encoded = items
            .iter()
            .map(|it| match *it {
                ItemOutcome::Created(id) => (0, id.shard, id.sequence),
                ItemOutcome::Deduped(id) => (1, id.shard, id.sequence),
                ItemOutcome::Expired => (2, 0, 0),
                ItemOutcome::Resumed(id) => (3, id.shard, id.sequence),
            })
            .collect();
        Self {
            log_index,
            leader_term,
            created_count,
            deduped_count,
            expired_count,
            items: encoded,
        }
    }
}

openraft::declare_raft_types!(
    pub TypeConfig:
        D = BatchRequest,
        R = BatchResponse,
        Node = BasicNode,
        LeaderId = openraft::impls::leader_id_std::LeaderId<u64, u64>,
);

pub type OpenRaft = openraft::Raft<TypeConfig, storage::SpikeStateMachine>;
