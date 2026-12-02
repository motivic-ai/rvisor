//! Production pure-Rust, zero-dependency, `#![forbid(unsafe_code)]` Multi-Raft
//! consensus engine (`rvisor-infra-log` M5 Package C1).
//!
//! Architecture:
//! - [`core`]: 100% pure sans-I/O [`RaftCore`] state machine (PreVote, pipelined
//!   `AppendEntries` with O(1)-RTT conflict hints, linearizable `ReadIndex`,
//!   Raft §6 dynamic membership changes, and log compaction / `InstallSnapshot`).
//! - [`wal`]: Dedicated async group-commit WAL writer thread + atomic snapshot
//!   persistence (`RVLW` / `RVLS` CRC-32 framed format).
//! - [`wire`] & [`transport`]: Stream-safe `RVRF` v1 binary wire framing and
//!   persistent `TCP_NODELAY` transport with bounded per-peer outbound queues.
//! - [`node`]: Generic reusable [`RaftNode<S>`] and [`ReplicatedLog`] trait shared
//!   across request-log shards (C1), worker membership (C0), and volumes (M9).
//! - [`shard`]: [`ReplicatedShardLog`] wrapping N1's [`crate::ShardLog`] with
//!   compact binary [`ShardCommand`] batches.
//!
//! Leader reads without a ReadIndex round: [`ReplicatedLog::has_lease`], with the safety
//! argument on [`RaftCore::lease_until_ms`]. A failed proposal says whether a resend can
//! apply it twice: see [`RaftError`].

pub mod core;
pub mod node;
pub mod shard;
pub mod transport;
pub mod wal;
pub mod wire;

pub use core::{
    CommittedEntry, DEFAULT_ELECTION_TIMEOUT_MAX_MS, DEFAULT_ELECTION_TIMEOUT_MIN_MS,
    DEFAULT_HEARTBEAT_INTERVAL_MS, DEFAULT_LEASE_MARGIN_MS, HardState, MIN_LEASE_MARGIN_MS,
    PersistAck, PersistRequest, RaftCore, RaftCoreConfig, RaftEffect, RaftError, RecoveredState,
    Role, Snapshot,
};
pub use node::{
    BoundRaftNode, CommitReceipt, NoopStateMachine, PendingProposal, RaftConfig, RaftNode,
    ReplicatedLog, StateMachine,
};
pub use shard::{
    CreateBatchItem, CreateBatchOutcome, ReplicatedShardLog, ShardCommand, ShardStateMachine,
};
pub use transport::{
    DEFAULT_RAFT_TLS_SERVER_NAME, PartitionControl, RaftPeerMtlsConfig, TcpTransport,
};
pub use wal::{RaftWal, WAL_EXTENT, WalDurability, WalGrowth, WalWriter};
pub use wire::{
    ClusterConfig, ConfChange, DEFAULT_SNAPSHOT_CHUNK_BYTES, EntryKind, LogEntry,
    MAX_APPEND_ENTRIES_BYTES, MAX_PROPOSAL_BYTES, MAX_RAFT_FRAME_PAYLOAD, MAX_SNAPSHOT_BYTES,
    MAX_TOTAL_SNAPSHOT_BYTES, NodeId, RAFT_FRAME_HEADER_LEN, RAFT_FRAME_MAGIC, RAFT_WIRE_VERSION,
    RaftFrameHeader, RaftRpc, RaftWireError, read_raft_frame, write_raft_frame,
};
