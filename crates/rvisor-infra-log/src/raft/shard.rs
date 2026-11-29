//! Replicated request-log shard (`ReplicatedShardLog`) wrapping N1's [`ShardLog`]
//! inside a deterministic Raft [`StateMachine`].
//!
//! Preserves every N1 invariant across quorum failover, compaction, and
//! `InstallSnapshot`:
//! - Exact-once `RequestId -> JobId` idempotency until each request's deadline
//! - Strictly monotonic shard-local `JobId { shard, sequence }` independent of log index
//! - Automatic monotonic `LeaderTerm` sync (aborting stale open `MoveIntent`s on takeover)
//! - O(1) live placement lookup, two-phase move fencing, and deduplicated terminal exits
//! - `live_job_roots()` for registry GC mark

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use rvisor_protocol::{
    Attempt, ExitRecord, JobCreateRequest, JobId, LeaderTerm, PlacementEpoch, PlacementKind,
    PlacementRecord, RECORD_VERSION, ShardId, WorkerId,
};

use crate::log::{CompactionStats, ExitOutcome, JobEntry, LiveJobRoot, PlacementOutcome, ShardLog};
use crate::raft::core::RaftError;
use crate::raft::node::{BoundRaftNode, RaftConfig, RaftNode, ReplicatedLog, StateMachine};
use crate::raft::wire::NodeId;
use crate::util::FastBuildHasher;

const CMD_CREATE_BATCH: u8 = 1;
const CMD_PLACEMENT: u8 = 2;
const CMD_EXIT: u8 = 3;
const CMD_MOVE_BEGIN: u8 = 4;
const CMD_MOVE_COMMIT: u8 = 5;
const CMD_MOVE_ABORT: u8 = 6;
const CMD_COMPACT: u8 = 7;

const REPLY_OK: u8 = 0;
const REPLY_ERR: u8 = 1;

const ITEM_CREATED: u8 = 0;
const ITEM_DEDUPED: u8 = 1;
const ITEM_ERR: u8 = 2;

/// Replicated command batch applied deterministically to a shard's [`ShardLog`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShardCommand {
    /// Packed batch of 192-byte [`JobCreateRequest`]s evaluated at replicated `now_unix_ms`.
    CreateBatch {
        now_unix_ms: u64,
        requests: Vec<JobCreateRequest>,
    },
    /// Commit a [`PlacementRecord`] (`Assigned`, `MoveIntent`, or `MoveAborted`).
    Placement(PlacementRecord),
    /// Commit an [`ExitRecord`].
    Exit(ExitRecord),
    /// Open a two-phase live-move intent from `source_worker_id` to `target_worker_id`.
    MoveBegin {
        job_id: JobId,
        source_worker_id: WorkerId,
        target_worker_id: WorkerId,
        attempt: Attempt,
        epoch: PlacementEpoch,
    },
    /// Commit an open live-move intent onto `target_worker_id`.
    MoveCommit {
        job_id: JobId,
        target_worker_id: WorkerId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        egress_block: u64,
        control_port: u16,
    },
    /// Abort an open live-move intent, leaving the source placement intact.
    MoveAbort {
        job_id: JobId,
        worker_id: WorkerId,
        attempt: Attempt,
        epoch: PlacementEpoch,
    },
    /// Deterministically prune expired `RequestId` dedup entries at `now_unix_ms`.
    Compact { now_unix_ms: u64 },
}

impl ShardCommand {
    /// Encode a pre-packed buffer of 192-byte [`JobCreateRequest`]s directly into a
    /// `CreateBatch` command payload without intermediate decoding/re-encoding.
    pub fn encode_packed_creates(
        now_unix_ms: u64,
        packed_records: &[u8],
    ) -> Result<Vec<u8>, RaftError> {
        if !packed_records
            .len()
            .is_multiple_of(JobCreateRequest::WIRE_LEN)
        {
            return Err(RaftError::Wire(format!(
                "packed create batch length {} is not a multiple of {}",
                packed_records.len(),
                JobCreateRequest::WIRE_LEN
            )));
        }
        let count = packed_records.len() / JobCreateRequest::WIRE_LEN;
        let count_u32 = u32::try_from(count)
            .map_err(|_| RaftError::Wire("create batch count overflow".into()))?;
        let mut out = Vec::with_capacity(13 + packed_records.len());
        out.push(CMD_CREATE_BATCH);
        out.extend_from_slice(&now_unix_ms.to_le_bytes());
        out.extend_from_slice(&count_u32.to_le_bytes());
        out.extend_from_slice(packed_records);
        Ok(out)
    }

    /// Encode this command into compact little-endian binary bytes.
    pub fn encode(&self) -> Result<Vec<u8>, RaftError> {
        match self {
            Self::CreateBatch {
                now_unix_ms,
                requests,
            } => {
                let count = u32::try_from(requests.len())
                    .map_err(|_| RaftError::Wire("create batch count overflow".into()))?;
                let mut out = Vec::with_capacity(13 + requests.len() * JobCreateRequest::WIRE_LEN);
                out.push(CMD_CREATE_BATCH);
                out.extend_from_slice(&now_unix_ms.to_le_bytes());
                out.extend_from_slice(&count.to_le_bytes());
                for req in requests {
                    let encoded = req.encode().map_err(|e| RaftError::Wire(e.to_string()))?;
                    out.extend_from_slice(&encoded);
                }
                Ok(out)
            }
            Self::Placement(rec) => {
                let encoded = rec.encode().map_err(|e| RaftError::Wire(e.to_string()))?;
                let mut out = Vec::with_capacity(1 + PlacementRecord::WIRE_LEN);
                out.push(CMD_PLACEMENT);
                out.extend_from_slice(&encoded);
                Ok(out)
            }
            Self::Exit(rec) => {
                let encoded = rec.encode().map_err(|e| RaftError::Wire(e.to_string()))?;
                let mut out = Vec::with_capacity(1 + ExitRecord::WIRE_LEN);
                out.push(CMD_EXIT);
                out.extend_from_slice(&encoded);
                Ok(out)
            }
            Self::MoveBegin {
                job_id,
                source_worker_id,
                target_worker_id,
                attempt,
                epoch,
            } => {
                let mut out = Vec::with_capacity(39);
                out.push(CMD_MOVE_BEGIN);
                out.extend_from_slice(&job_id.to_le_bytes());
                out.extend_from_slice(&source_worker_id.to_le_bytes());
                out.extend_from_slice(&target_worker_id.to_le_bytes());
                out.extend_from_slice(&attempt.0.to_le_bytes());
                out.extend_from_slice(&epoch.0.to_le_bytes());
                Ok(out)
            }
            Self::MoveCommit {
                job_id,
                target_worker_id,
                attempt,
                epoch,
                egress_block,
                control_port,
            } => {
                let mut out = Vec::with_capacity(41);
                out.push(CMD_MOVE_COMMIT);
                out.extend_from_slice(&job_id.to_le_bytes());
                out.extend_from_slice(&target_worker_id.to_le_bytes());
                out.extend_from_slice(&attempt.0.to_le_bytes());
                out.extend_from_slice(&epoch.0.to_le_bytes());
                out.extend_from_slice(&egress_block.to_le_bytes());
                out.extend_from_slice(&control_port.to_le_bytes());
                Ok(out)
            }
            Self::MoveAbort {
                job_id,
                worker_id,
                attempt,
                epoch,
            } => {
                let mut out = Vec::with_capacity(31);
                out.push(CMD_MOVE_ABORT);
                out.extend_from_slice(&job_id.to_le_bytes());
                out.extend_from_slice(&worker_id.to_le_bytes());
                out.extend_from_slice(&attempt.0.to_le_bytes());
                out.extend_from_slice(&epoch.0.to_le_bytes());
                Ok(out)
            }
            Self::Compact { now_unix_ms } => {
                let mut out = Vec::with_capacity(9);
                out.push(CMD_COMPACT);
                out.extend_from_slice(&now_unix_ms.to_le_bytes());
                Ok(out)
            }
        }
    }
}

/// Outcome of a single create/resume request inside [`CreateBatchOutcome`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CreateBatchItem {
    Created(JobId),
    Deduplicated(JobId),
    Error(String),
}

/// Result returned once a [`ShardCommand::CreateBatch`] commits and applies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateBatchOutcome {
    pub log_index: u64,
    pub leader_term: LeaderTerm,
    pub created_count: u32,
    pub deduplicated_count: u32,
    pub error_count: u32,
    pub items: Vec<CreateBatchItem>,
}

/// Raft [`StateMachine`] wrapping N1's in-memory [`ShardLog`].
pub struct ShardStateMachine {
    log: ShardLog,
    control_ports: HashMap<u64, u16, FastBuildHasher>,
    last_applied_raft_index: u64,
}

impl ShardStateMachine {
    pub fn new(shard_id: ShardId) -> Self {
        Self {
            log: ShardLog::in_memory(shard_id, LeaderTerm(0)),
            control_ports: HashMap::with_hasher(FastBuildHasher::new()),
            last_applied_raft_index: 0,
        }
    }

    pub fn shard_log(&self) -> &ShardLog {
        &self.log
    }

    pub fn control_port(&self, job_id: JobId) -> Option<u16> {
        if job_id.shard != self.log.shard_id() {
            return None;
        }
        self.control_ports.get(&job_id.sequence).copied()
    }

    fn sync_leader_term(&mut self, term: LeaderTerm) -> LeaderTerm {
        if term > self.log.leader_term() {
            let _ = self.log.advance_leader_term(term);
        }
        self.log.leader_term()
    }
}

impl StateMachine for ShardStateMachine {
    fn apply(&mut self, index: u64, term: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        if index <= self.last_applied_raft_index {
            return Vec::new();
        }
        self.last_applied_raft_index = index;
        let active_term = self.sync_leader_term(term);

        let Some(&tag) = payload.first() else {
            return encode_err_reply("empty shard command");
        };

        match tag {
            CMD_CREATE_BATCH => self.apply_create_batch(&payload[1..]),
            CMD_PLACEMENT => self.apply_placement(active_term, &payload[1..]),
            CMD_EXIT => self.apply_exit(active_term, &payload[1..]),
            CMD_MOVE_BEGIN => self.apply_move_begin(active_term, &payload[1..]),
            CMD_MOVE_COMMIT => self.apply_move_commit(active_term, &payload[1..]),
            CMD_MOVE_ABORT => self.apply_move_abort(active_term, &payload[1..]),
            CMD_COMPACT => self.apply_compact(&payload[1..]),
            other => encode_err_reply(&format!("unknown shard command tag: {other}")),
        }
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        self.log.encode_snapshot().map_err(|e| e.to_string())
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        let restored = ShardLog::from_snapshot(bytes).map_err(|e| e.to_string())?;
        self.log = restored;
        self.control_ports.clear();
        self.last_applied_raft_index = 0;
        Ok(())
    }
}

impl ShardStateMachine {
    fn apply_create_batch(&mut self, body: &[u8]) -> Vec<u8> {
        if body.len() < 12 {
            return encode_err_reply("truncated create batch header");
        }
        let now_unix_ms = u64::from_le_bytes(body[0..8].try_into().unwrap());
        let count = u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
        let records_buf = &body[12..];
        if records_buf.len() != count * JobCreateRequest::WIRE_LEN {
            return encode_err_reply("create batch payload length mismatch");
        }

        let mut out = Vec::with_capacity(17 + count * 11);
        out.push(REPLY_OK);
        out.extend_from_slice(&0u32.to_le_bytes()); // created_count placeholder
        out.extend_from_slice(&0u32.to_le_bytes()); // deduped_count placeholder
        out.extend_from_slice(&0u32.to_le_bytes()); // error_count placeholder
        out.extend_from_slice(&(count as u32).to_le_bytes());

        let mut created = 0u32;
        let mut deduped = 0u32;
        let mut errors = 0u32;

        self.log.reserve_for_creates(count);
        let (chunks, _) = records_buf.as_chunks::<{ JobCreateRequest::WIRE_LEN }>();
        for chunk in chunks {
            match JobCreateRequest::decode(chunk) {
                Ok(req) => match self.log.append_validated_create_in_memory(req, now_unix_ms) {
                    Ok(outcome) => {
                        if outcome.deduplicated {
                            deduped += 1;
                            out.push(ITEM_DEDUPED);
                        } else {
                            created += 1;
                            out.push(ITEM_CREATED);
                        }
                        out.extend_from_slice(&outcome.job_id.to_le_bytes());
                    }
                    Err(err) => {
                        errors += 1;
                        let msg = err.to_string();
                        out.push(ITEM_ERR);
                        let len = u16::try_from(msg.len()).unwrap_or(u16::MAX);
                        out.extend_from_slice(&len.to_le_bytes());
                        out.extend_from_slice(&msg.as_bytes()[..len as usize]);
                    }
                },
                Err(err) => {
                    errors += 1;
                    let msg = err.to_string();
                    out.push(ITEM_ERR);
                    let len = u16::try_from(msg.len()).unwrap_or(u16::MAX);
                    out.extend_from_slice(&len.to_le_bytes());
                    out.extend_from_slice(&msg.as_bytes()[..len as usize]);
                }
            }
        }

        out[1..5].copy_from_slice(&created.to_le_bytes());
        out[5..9].copy_from_slice(&deduped.to_le_bytes());
        out[9..13].copy_from_slice(&errors.to_le_bytes());
        out
    }

    fn apply_placement(&mut self, active_term: LeaderTerm, body: &[u8]) -> Vec<u8> {
        if body.len() != PlacementRecord::WIRE_LEN {
            return encode_err_reply("invalid placement command length");
        }
        let rec = match PlacementRecord::decode(body) {
            Ok(r) => r,
            Err(e) => return encode_err_reply(&e.to_string()),
        };
        match self.log.append_placement(active_term, rec) {
            Ok(outcome) => encode_placement_outcome(outcome),
            Err(e) => encode_err_reply(&e.to_string()),
        }
    }

    fn apply_exit(&mut self, active_term: LeaderTerm, body: &[u8]) -> Vec<u8> {
        if body.len() != ExitRecord::WIRE_LEN {
            return encode_err_reply("invalid exit command length");
        }
        let rec = match ExitRecord::decode(body) {
            Ok(r) => r,
            Err(e) => return encode_err_reply(&e.to_string()),
        };
        match self.log.append_exit(active_term, rec) {
            Ok(outcome) => {
                if matches!(outcome, ExitOutcome::Recorded { .. }) {
                    self.control_ports.remove(&rec.job_id.sequence);
                }
                encode_exit_outcome(outcome)
            }
            Err(e) => encode_err_reply(&e.to_string()),
        }
    }

    fn apply_move_begin(&mut self, active_term: LeaderTerm, body: &[u8]) -> Vec<u8> {
        if body.len() != 38 {
            return encode_err_reply("invalid move_begin command length");
        }
        let job_id = JobId::from_le_bytes(body[0..10].try_into().unwrap());
        let source_worker_id = u64::from_le_bytes(body[10..18].try_into().unwrap());
        let target_worker_id = u64::from_le_bytes(body[18..26].try_into().unwrap());
        let attempt = Attempt(u32::from_le_bytes(body[26..30].try_into().unwrap()));
        let epoch = PlacementEpoch(u64::from_le_bytes(body[30..38].try_into().unwrap()));

        let Some(cur) = self.log.placement(job_id) else {
            return encode_err_reply("move_begin: job has no current placement");
        };
        if cur.worker_id != source_worker_id {
            return encode_err_reply("move_begin: source_worker_id mismatch");
        }
        let intent = PlacementRecord {
            record_version: RECORD_VERSION,
            kind: PlacementKind::MoveIntent,
            job_id,
            worker_id: target_worker_id,
            epoch,
            network_id: cur.network_id,
            egress_block: cur.egress_block,
            attempt,
        };
        match self.log.append_placement(active_term, intent) {
            Ok(outcome) => encode_placement_outcome(outcome),
            Err(e) => encode_err_reply(&e.to_string()),
        }
    }

    fn apply_move_commit(&mut self, active_term: LeaderTerm, body: &[u8]) -> Vec<u8> {
        if body.len() != 40 {
            return encode_err_reply("invalid move_commit command length");
        }
        let job_id = JobId::from_le_bytes(body[0..10].try_into().unwrap());
        let target_worker_id = u64::from_le_bytes(body[10..18].try_into().unwrap());
        let attempt = Attempt(u32::from_le_bytes(body[18..22].try_into().unwrap()));
        let epoch = PlacementEpoch(u64::from_le_bytes(body[22..30].try_into().unwrap()));
        let egress_block = u64::from_le_bytes(body[30..38].try_into().unwrap());
        let control_port = u16::from_le_bytes(body[38..40].try_into().unwrap());

        let network_id = self
            .log
            .open_move_intent(job_id)
            .map_or(0, |intent| intent.network_id);
        let committed = PlacementRecord {
            record_version: RECORD_VERSION,
            kind: PlacementKind::Assigned,
            job_id,
            worker_id: target_worker_id,
            epoch,
            network_id,
            egress_block,
            attempt,
        };
        match self.log.append_placement(active_term, committed) {
            Ok(outcome) => {
                self.control_ports.insert(job_id.sequence, control_port);
                encode_placement_outcome(outcome)
            }
            Err(e) => encode_err_reply(&e.to_string()),
        }
    }

    fn apply_move_abort(&mut self, active_term: LeaderTerm, body: &[u8]) -> Vec<u8> {
        if body.len() != 30 {
            return encode_err_reply("invalid move_abort command length");
        }
        let job_id = JobId::from_le_bytes(body[0..10].try_into().unwrap());
        let worker_id = u64::from_le_bytes(body[10..18].try_into().unwrap());
        let attempt = Attempt(u32::from_le_bytes(body[18..22].try_into().unwrap()));
        let epoch = PlacementEpoch(u64::from_le_bytes(body[22..30].try_into().unwrap()));

        let aborted = PlacementRecord {
            record_version: RECORD_VERSION,
            kind: PlacementKind::MoveAborted,
            job_id,
            worker_id,
            epoch,
            network_id: 0,
            egress_block: 0,
            attempt,
        };
        match self.log.append_placement(active_term, aborted) {
            Ok(outcome) => encode_placement_outcome(outcome),
            Err(e) => encode_err_reply(&e.to_string()),
        }
    }

    fn apply_compact(&mut self, body: &[u8]) -> Vec<u8> {
        if body.len() != 8 {
            return encode_err_reply("invalid compact command length");
        }
        let now_unix_ms = u64::from_le_bytes(body[0..8].try_into().unwrap());
        match self.log.compact(now_unix_ms) {
            Ok(stats) => {
                let mut out = Vec::with_capacity(33);
                out.push(REPLY_OK);
                out.extend_from_slice(&(stats.pruned_dedup_entries as u64).to_le_bytes());
                out.extend_from_slice(&(stats.retained_dedup_entries as u64).to_le_bytes());
                out.extend_from_slice(&(stats.job_count as u64).to_le_bytes());
                out.extend_from_slice(&stats.snapshot_log_index.to_le_bytes());
                out
            }
            Err(e) => encode_err_reply(&e.to_string()),
        }
    }
}

/// High-level replicated request-log shard backed by [`RaftNode<ShardStateMachine>`].
pub struct ReplicatedShardLog {
    shard_id: ShardId,
    node: RaftNode<ShardStateMachine>,
}

impl ReplicatedShardLog {
    /// Pre-bind an ephemeral loopback listener for a `ReplicatedShardLog` replica.
    pub fn bind_ephemeral() -> Result<BoundRaftNode<ShardStateMachine>, RaftError> {
        BoundRaftNode::bind_ephemeral()
    }

    /// Spawn a replicated shard replica for `shard_id`.
    pub fn spawn(
        shard_id: ShardId,
        config: RaftConfig,
        bound: Option<BoundRaftNode<ShardStateMachine>>,
    ) -> Result<Self, RaftError> {
        let sm = ShardStateMachine::new(shard_id);
        let node = RaftNode::spawn(config, sm, bound)?;
        Ok(Self { shard_id, node })
    }

    pub fn shard_id(&self) -> ShardId {
        self.shard_id
    }

    pub fn node(&self) -> &RaftNode<ShardStateMachine> {
        &self.node
    }

    pub fn node_id(&self) -> NodeId {
        self.node.node_id()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.node.local_addr()
    }

    pub fn is_leader(&self) -> bool {
        self.node.is_leader()
    }

    pub fn leader_id(&self) -> Option<NodeId> {
        self.node.leader_id()
    }

    pub fn leader_term(&self) -> LeaderTerm {
        self.node.leader_term()
    }

    pub fn commit_index(&self) -> u64 {
        self.node.commit_index()
    }

    pub fn applied_index(&self) -> u64 {
        self.node.applied_index()
    }

    pub fn snapshot_index(&self) -> u64 {
        self.node.snapshot_index()
    }

    pub fn set_partitioned(&self, isolated: bool) {
        self.node.set_partitioned(isolated);
    }

    pub fn shutdown(&self) {
        self.node.shutdown();
    }

    pub fn kill(&self) {
        self.node.kill();
    }

    /// Replicate and apply a batch of [`JobCreateRequest`]s evaluated at `now_unix_ms`.
    pub fn append_creates(
        &self,
        now_unix_ms: u64,
        requests: Vec<JobCreateRequest>,
    ) -> Result<CreateBatchOutcome, RaftError> {
        let payload = ShardCommand::CreateBatch {
            now_unix_ms,
            requests,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_create_batch_reply(receipt.index, receipt.term, &receipt.response)
    }

    /// Replicate and apply a pre-packed 192B/record create batch with an explicit timeout.
    pub fn append_packed_creates_timeout(
        &self,
        now_unix_ms: u64,
        packed_records: &[u8],
        timeout: Duration,
    ) -> Result<CreateBatchOutcome, RaftError> {
        let payload = ShardCommand::encode_packed_creates(now_unix_ms, packed_records)?;
        let receipt = self.node.propose_with_timeout(payload, None, timeout)?;
        decode_create_batch_reply(receipt.index, receipt.term, &receipt.response)
    }

    /// Replicate and apply a [`PlacementRecord`].
    pub fn append_placement(&self, record: PlacementRecord) -> Result<PlacementOutcome, RaftError> {
        let payload = ShardCommand::Placement(record).encode()?;
        let receipt = self.node.propose(payload)?;
        decode_placement_reply(&receipt.response)
    }

    /// Replicate and apply an [`ExitRecord`].
    pub fn append_exit(&self, record: ExitRecord) -> Result<ExitOutcome, RaftError> {
        let payload = ShardCommand::Exit(record).encode()?;
        let receipt = self.node.propose(payload)?;
        decode_exit_reply(&receipt.response)
    }

    /// Replicate and apply a two-phase [`ShardCommand::MoveBegin`].
    pub fn move_begin(
        &self,
        job_id: JobId,
        source_worker_id: WorkerId,
        target_worker_id: WorkerId,
        attempt: Attempt,
        epoch: PlacementEpoch,
    ) -> Result<PlacementOutcome, RaftError> {
        let payload = ShardCommand::MoveBegin {
            job_id,
            source_worker_id,
            target_worker_id,
            attempt,
            epoch,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_placement_reply(&receipt.response)
    }

    /// Replicate and apply a two-phase [`ShardCommand::MoveCommit`].
    pub fn move_commit(
        &self,
        job_id: JobId,
        target_worker_id: WorkerId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        egress_block: u64,
        control_port: u16,
    ) -> Result<PlacementOutcome, RaftError> {
        let payload = ShardCommand::MoveCommit {
            job_id,
            target_worker_id,
            attempt,
            epoch,
            egress_block,
            control_port,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_placement_reply(&receipt.response)
    }

    /// Replicate and apply a two-phase [`ShardCommand::MoveAbort`].
    pub fn move_abort(
        &self,
        job_id: JobId,
        worker_id: WorkerId,
        attempt: Attempt,
        epoch: PlacementEpoch,
    ) -> Result<PlacementOutcome, RaftError> {
        let payload = ShardCommand::MoveAbort {
            job_id,
            worker_id,
            attempt,
            epoch,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_placement_reply(&receipt.response)
    }

    /// Deterministically prune expired dedup entries across the quorum and compact the
    /// local Raft log into a durable snapshot up through the committed compaction entry.
    pub fn compact(&self, now_unix_ms: u64) -> Result<CompactionStats, RaftError> {
        let payload = ShardCommand::Compact { now_unix_ms }.encode()?;
        let receipt = self.node.propose(payload)?;
        let stats = decode_compact_reply(&receipt.response)?;
        self.node.compact_up_to(receipt.index)?;
        Ok(stats)
    }

    /// Linearizable O(1) lookup of `job_id`'s current live [`PlacementRecord`].
    pub fn read_placement(&self, job_id: JobId) -> Result<Option<PlacementRecord>, RaftError> {
        self.node
            .linearizable_query(move |sm| sm.log.placement(job_id))
    }

    /// Linearizable lookup of `job_id`'s materialized [`JobEntry`].
    pub fn read_job(&self, job_id: JobId) -> Result<Option<JobEntry>, RaftError> {
        self.node
            .linearizable_query(move |sm| sm.log.job(job_id).cloned())
    }

    /// Linearizable query returning manifest/spec blob roots for every live job.
    pub fn live_job_roots(&self) -> Result<Vec<LiveJobRoot>, RaftError> {
        self.node.linearizable_query(|sm| {
            let mut roots = sm.log.live_job_roots();
            roots.sort_unstable_by_key(|r| r.job_id);
            roots
        })
    }

    pub fn add_learner(&self, node_id: NodeId, addr: SocketAddr) -> Result<u64, RaftError> {
        self.node.add_learner(node_id, addr)
    }

    pub fn promote_learner(&self, node_id: NodeId) -> Result<u64, RaftError> {
        self.node.promote_learner(node_id)
    }

    pub fn remove_voter(&self, node_id: NodeId) -> Result<u64, RaftError> {
        self.node.remove_voter(node_id)
    }

    pub fn is_learner_caught_up(&self, learner_id: NodeId, target_index: u64) -> bool {
        self.node.is_learner_caught_up(learner_id, target_index)
    }

    pub fn wait_learner_caught_up(
        &self,
        learner_id: NodeId,
        target_index: u64,
        timeout: Duration,
    ) -> Result<(), RaftError> {
        self.node
            .wait_learner_caught_up(learner_id, target_index, timeout)
    }

    /// Materialize a local consistent [`ShardLog`] snapshot of this replica's applied state.
    pub fn snapshot_state(&self) -> Result<ShardLog, RaftError> {
        let bytes = self
            .node
            .query_state(|sm| sm.encode_snapshot())?
            .map_err(RaftError::Snapshot)?;
        ShardLog::from_snapshot(&bytes).map_err(|e| RaftError::Snapshot(e.to_string()))
    }
}

// --- Reply encoding / decoding helpers ---

fn encode_err_reply(msg: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + msg.len());
    out.push(REPLY_ERR);
    let len = u32::try_from(msg.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&msg.as_bytes()[..len as usize]);
    out
}

fn check_ok_reply(resp: &[u8]) -> Result<&[u8], RaftError> {
    let Some(&status) = resp.first() else {
        return Err(RaftError::StateMachine("empty state machine reply".into()));
    };
    if status == REPLY_OK {
        return Ok(&resp[1..]);
    }
    if status == REPLY_ERR && resp.len() >= 5 {
        let len = u32::from_le_bytes(resp[1..5].try_into().unwrap()) as usize;
        let msg = resp
            .get(5..5 + len)
            .and_then(|s| std::str::from_utf8(s).ok())
            .unwrap_or("state machine error");
        return Err(RaftError::StateMachine(msg.to_owned()));
    }
    Err(RaftError::StateMachine(
        "malformed state machine reply".into(),
    ))
}

fn encode_placement_outcome(o: PlacementOutcome) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + PlacementRecord::WIRE_LEN + 16);
    out.push(REPLY_OK);
    out.extend_from_slice(&o.record.encode().expect("valid placement record"));
    out.extend_from_slice(&o.next_epoch.0.to_le_bytes());
    out.extend_from_slice(&o.log_index.to_le_bytes());
    out
}

fn decode_placement_reply(resp: &[u8]) -> Result<PlacementOutcome, RaftError> {
    let body = check_ok_reply(resp)?;
    if body.len() != PlacementRecord::WIRE_LEN + 16 {
        return Err(RaftError::StateMachine(
            "invalid placement reply len".into(),
        ));
    }
    let record = PlacementRecord::decode(&body[..PlacementRecord::WIRE_LEN])
        .map_err(|e| RaftError::Wire(e.to_string()))?;
    let next_epoch = PlacementEpoch(u64::from_le_bytes(
        body[PlacementRecord::WIRE_LEN..PlacementRecord::WIRE_LEN + 8]
            .try_into()
            .unwrap(),
    ));
    let log_index = u64::from_le_bytes(
        body[PlacementRecord::WIRE_LEN + 8..PlacementRecord::WIRE_LEN + 16]
            .try_into()
            .unwrap(),
    );
    Ok(PlacementOutcome {
        record,
        next_epoch,
        log_index,
    })
}

fn encode_exit_outcome(o: ExitOutcome) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + ExitRecord::WIRE_LEN + 16);
    out.push(REPLY_OK);
    match o {
        ExitOutcome::Recorded {
            record,
            exit_count,
            log_index,
        } => {
            out.push(1);
            out.extend_from_slice(&record.encode().expect("valid exit record"));
            out.extend_from_slice(&exit_count.to_le_bytes());
            out.extend_from_slice(&log_index.to_le_bytes());
        }
        ExitOutcome::Deduplicated { record, exit_count } => {
            out.push(2);
            out.extend_from_slice(&record.encode().expect("valid exit record"));
            out.extend_from_slice(&exit_count.to_le_bytes());
        }
        ExitOutcome::NonTerminalMoved { record } => {
            out.push(3);
            out.extend_from_slice(&record.encode().expect("valid exit record"));
        }
    }
    out
}

fn decode_exit_reply(resp: &[u8]) -> Result<ExitOutcome, RaftError> {
    let body = check_ok_reply(resp)?;
    if body.len() < 1 + ExitRecord::WIRE_LEN {
        return Err(RaftError::StateMachine("truncated exit reply".into()));
    }
    let kind = body[0];
    let record = ExitRecord::decode(&body[1..1 + ExitRecord::WIRE_LEN])
        .map_err(|e| RaftError::Wire(e.to_string()))?;
    let rest = &body[1 + ExitRecord::WIRE_LEN..];
    match kind {
        1 if rest.len() == 16 => Ok(ExitOutcome::Recorded {
            record,
            exit_count: u64::from_le_bytes(rest[0..8].try_into().unwrap()),
            log_index: u64::from_le_bytes(rest[8..16].try_into().unwrap()),
        }),
        2 if rest.len() == 8 => Ok(ExitOutcome::Deduplicated {
            record,
            exit_count: u64::from_le_bytes(rest[0..8].try_into().unwrap()),
        }),
        3 if rest.is_empty() => Ok(ExitOutcome::NonTerminalMoved { record }),
        _ => Err(RaftError::StateMachine("invalid exit outcome reply".into())),
    }
}

fn decode_create_batch_reply(
    log_index: u64,
    leader_term: LeaderTerm,
    resp: &[u8],
) -> Result<CreateBatchOutcome, RaftError> {
    let body = check_ok_reply(resp)?;
    if body.len() < 16 {
        return Err(RaftError::StateMachine(
            "truncated create batch reply".into(),
        ));
    }
    let created_count = u32::from_le_bytes(body[0..4].try_into().unwrap());
    let deduplicated_count = u32::from_le_bytes(body[4..8].try_into().unwrap());
    let error_count = u32::from_le_bytes(body[8..12].try_into().unwrap());
    let count = u32::from_le_bytes(body[12..16].try_into().unwrap()) as usize;

    let mut pos = 16usize;
    let mut items = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let Some(&tag) = body.get(pos) else {
            return Err(RaftError::StateMachine("truncated create item".into()));
        };
        pos += 1;
        match tag {
            ITEM_CREATED | ITEM_DEDUPED => {
                if pos + JobId::WIRE_LEN > body.len() {
                    return Err(RaftError::StateMachine("truncated create job_id".into()));
                }
                let id = JobId::from_le_bytes(body[pos..pos + JobId::WIRE_LEN].try_into().unwrap());
                pos += JobId::WIRE_LEN;
                if tag == ITEM_CREATED {
                    items.push(CreateBatchItem::Created(id));
                } else {
                    items.push(CreateBatchItem::Deduplicated(id));
                }
            }
            ITEM_ERR => {
                if pos + 2 > body.len() {
                    return Err(RaftError::StateMachine("truncated create err len".into()));
                }
                let len = u16::from_le_bytes(body[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if pos + len > body.len() {
                    return Err(RaftError::StateMachine("truncated create err msg".into()));
                }
                let msg = std::str::from_utf8(&body[pos..pos + len])
                    .unwrap_or("error")
                    .to_owned();
                pos += len;
                items.push(CreateBatchItem::Error(msg));
            }
            _ => return Err(RaftError::StateMachine("invalid create item tag".into())),
        }
    }

    Ok(CreateBatchOutcome {
        log_index,
        leader_term,
        created_count,
        deduplicated_count,
        error_count,
        items,
    })
}

fn decode_compact_reply(resp: &[u8]) -> Result<CompactionStats, RaftError> {
    let body = check_ok_reply(resp)?;
    if body.len() != 32 {
        return Err(RaftError::StateMachine("invalid compact reply len".into()));
    }
    Ok(CompactionStats {
        pruned_dedup_entries: u64::from_le_bytes(body[0..8].try_into().unwrap()) as usize,
        retained_dedup_entries: u64::from_le_bytes(body[8..16].try_into().unwrap()) as usize,
        job_count: u64::from_le_bytes(body[16..24].try_into().unwrap()) as usize,
        snapshot_log_index: u64::from_le_bytes(body[24..32].try_into().unwrap()),
    })
}
