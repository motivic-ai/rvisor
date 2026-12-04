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
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobId, Digest, ExitReason, ExitRecord, JobCreateRequest, JobId, LeaderTerm,
    PlacementEpoch, PlacementKind, PlacementRecord, RECORD_VERSION, ShardId, TenantId, WorkerId,
};

use crate::error::LogError;
use crate::log::{
    CURRENT_SHARD_SM_VERSION, CompactionStats, ExitOutcome, JobEntry, LiveJobRoot,
    PlacementOutcome, SHARD_SM_VERSION_V1, SHARD_SM_VERSION_V2, ShardCapabilities, ShardLog,
    ShardStateMachineVersion,
};
use crate::raft::core::RaftError;
use crate::raft::node::{
    BoundRaftNode, CommitReceipt, RaftConfig, RaftNode, ReplicatedLog, StateMachine,
};
use crate::raft::transport::{
    RaftPeerMtlsConfig, probe_peer_capability_with_mtls, set_local_capability_version,
};
use crate::raft::wire::NodeId;
use crate::util::{FastBuildHasher, crc32_ieee};

const PEER_CAP_PROBE_TIMEOUT: Duration = Duration::from_millis(50);
const PEER_CAP_RETRY_REACHABLE: Duration = Duration::from_millis(50);
const PEER_CAP_RETRY_UNREACHABLE: Duration = Duration::from_millis(250);

const SHARD_SM_SNAP_MAGIC: [u8; 4] = *b"RVSM";
const SHARD_SM_SNAP_VERSION: u16 = 2;
const SHARD_SM_SNAP_HEADER_LEN: usize = 16;

const CMD_CREATE_BATCH: u8 = 1;
const CMD_PLACEMENT: u8 = 2;
const CMD_EXIT: u8 = 3;
const CMD_MOVE_BEGIN: u8 = 4;
const CMD_MOVE_COMMIT: u8 = 5;
const CMD_MOVE_ABORT: u8 = 6;
const CMD_COMPACT: u8 = 7;
const CMD_MANIFEST_OWNER: u8 = 8;
const CMD_SET_SM_VERSION: u8 = 9;
const CMD_REMOVE_MANIFEST_OWNER: u8 = 10;

const REPLY_OK: u8 = 0;
const REPLY_ERR: u8 = 1;

const ITEM_CREATED: u8 = 0;
const ITEM_DEDUPED: u8 = 1;
const ITEM_ERR: u8 = 2;

/// Replicated command batch applied deterministically to a shard's [`ShardLog`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShardCommand {
    /// Packed batch of 256-byte [`JobCreateRequest`]s evaluated at replicated `now_unix_ms`.
    CreateBatch {
        now_unix_ms: u64,
        requests: Vec<JobCreateRequest>,
    },
    /// Commit a [`PlacementRecord`] (`Assigned`, `MoveIntent`, or `MoveAborted`).
    Placement(PlacementRecord),
    /// Commit an [`ExitRecord`] with an optional result blob.
    Exit {
        record: ExitRecord,
        result: Option<BlobId>,
    },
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
    /// `manifest` is a committed snapshot of `job_id`; the job's tenant owns it.
    /// Gated on [`SHARD_SM_VERSION_V2`]: a leader that runs below it refuses to propose this.
    ManifestOwner {
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    },
    /// Raise the state-machine version on every replica at one Raft log index. A group now
    /// starts at its supported version, so only a log written before that holds this command.
    SetStateMachineVersion { version: ShardStateMachineVersion },
    /// Remove `(tenant_id, manifest)` ownership and clear `last_snapshot` on matching jobs of
    /// `tenant_id`. Gated on [`SHARD_SM_VERSION_V2`].
    RemoveManifestOwner {
        tenant_id: TenantId,
        manifest: Digest,
    },
}

impl ShardCommand {
    /// Encode a pre-packed buffer of 256-byte [`JobCreateRequest`]s directly into a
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
            Self::Exit { record, result } => {
                let encoded = record
                    .encode()
                    .map_err(|e| RaftError::Wire(e.to_string()))?;
                let extra = if result.is_some() {
                    1 + BlobId::WIRE_LEN
                } else {
                    1
                };
                let mut out = Vec::with_capacity(1 + ExitRecord::WIRE_LEN + extra);
                out.push(CMD_EXIT);
                out.extend_from_slice(&encoded);
                match result {
                    None => out.push(0),
                    Some(blob) => {
                        out.push(1);
                        out.extend_from_slice(&blob.to_bytes());
                    }
                }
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
            Self::ManifestOwner {
                job_id,
                manifest,
                capture_incarnation,
            } => {
                let mut out = Vec::with_capacity(1 + JobId::WIRE_LEN + 32 + 8);
                out.push(CMD_MANIFEST_OWNER);
                out.extend_from_slice(&job_id.to_le_bytes());
                out.extend_from_slice(manifest);
                out.extend_from_slice(&capture_incarnation.to_le_bytes());
                Ok(out)
            }
            Self::SetStateMachineVersion { version } => {
                let mut out = Vec::with_capacity(3);
                out.push(CMD_SET_SM_VERSION);
                out.extend_from_slice(&version.to_le_bytes());
                Ok(out)
            }
            Self::RemoveManifestOwner {
                tenant_id,
                manifest,
            } => {
                let mut out = Vec::with_capacity(1 + 8 + 32);
                out.push(CMD_REMOVE_MANIFEST_OWNER);
                out.extend_from_slice(&tenant_id.to_le_bytes());
                out.extend_from_slice(manifest);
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
    supported_version: ShardStateMachineVersion,
    applied_sm_version: Arc<AtomicU16>,
    control_ports: HashMap<u64, u16, FastBuildHasher>,
    last_applied_raft_index: u64,
}

impl ShardStateMachine {
    pub fn new(shard_id: ShardId) -> Self {
        Self::with_versions(shard_id, CURRENT_SHARD_SM_VERSION, CURRENT_SHARD_SM_VERSION)
    }

    /// Construct a [`ShardStateMachine`] with an explicit binary `supported_version` and
    /// initial `effective_version` (clamped to `[SHARD_SM_VERSION_V1, supported_version]`).
    pub fn with_versions(
        shard_id: ShardId,
        supported_version: ShardStateMachineVersion,
        initial_effective_version: ShardStateMachineVersion,
    ) -> Self {
        let supported = supported_version.clamp(SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION);
        let effective = initial_effective_version.clamp(SHARD_SM_VERSION_V1, supported);
        let tracker = Arc::new(AtomicU16::new(effective));
        Self::with_versions_and_tracker(shard_id, supported, effective, tracker)
    }

    fn with_versions_and_tracker(
        shard_id: ShardId,
        supported_version: ShardStateMachineVersion,
        initial_effective_version: ShardStateMachineVersion,
        applied_sm_version: Arc<AtomicU16>,
    ) -> Self {
        let supported = supported_version.clamp(SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION);
        let effective = initial_effective_version.clamp(SHARD_SM_VERSION_V1, supported);
        applied_sm_version.store(effective, Ordering::Release);
        Self {
            log: ShardLog::in_memory_with_version(shard_id, LeaderTerm(0), effective),
            supported_version: supported,
            applied_sm_version,
            control_ports: HashMap::with_hasher(FastBuildHasher::new()),
            last_applied_raft_index: 0,
        }
    }

    pub fn shard_log(&self) -> &ShardLog {
        &self.log
    }

    pub fn state_machine_version(&self) -> ShardStateMachineVersion {
        self.log.state_machine_version()
    }

    pub fn supported_version(&self) -> ShardStateMachineVersion {
        self.supported_version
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
            CMD_MANIFEST_OWNER => {
                if self.supported_version < SHARD_SM_VERSION_V2 {
                    encode_err_reply(&format!("unknown shard command tag: {tag}"))
                } else {
                    self.apply_manifest_owner(active_term, &payload[1..])
                }
            }
            CMD_SET_SM_VERSION => {
                if self.supported_version < SHARD_SM_VERSION_V2 {
                    encode_err_reply(&format!("unknown shard command tag: {tag}"))
                } else {
                    self.apply_set_sm_version(&payload[1..])
                }
            }
            CMD_REMOVE_MANIFEST_OWNER => {
                if self.supported_version < SHARD_SM_VERSION_V2 {
                    encode_err_reply(&format!("unknown shard command tag: {tag}"))
                } else {
                    self.apply_remove_manifest_owner(active_term, &payload[1..])
                }
            }
            other => encode_err_reply(&format!("unknown shard command tag: {other}")),
        }
    }

    fn on_leader_noop(&mut self, term: LeaderTerm) {
        self.sync_leader_term(term);
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        let log_bytes = self.log.encode_snapshot().map_err(|e| e.to_string())?;
        let log_len = u32::try_from(log_bytes.len())
            .map_err(|_| "shard log snapshot exceeds u32::MAX".to_string())?;
        let mut ports: Vec<(u64, u16)> = self
            .control_ports
            .iter()
            .map(|(&seq, &port)| (seq, port))
            .collect();
        ports.sort_unstable_by_key(|&(seq, _)| seq);
        let cp_count = u32::try_from(ports.len())
            .map_err(|_| "control_ports count exceeds u32::MAX".to_string())?;

        let payload_len = 4usize
            .checked_add(log_bytes.len())
            .and_then(|n| n.checked_add(4))
            .and_then(|n| ports.len().checked_mul(10).and_then(|p| n.checked_add(p)))
            .ok_or_else(|| "shard state machine snapshot size overflow".to_string())?;

        let mut out = Vec::with_capacity(SHARD_SM_SNAP_HEADER_LEN + payload_len);
        out.resize(SHARD_SM_SNAP_HEADER_LEN, 0);
        out.extend_from_slice(&log_len.to_le_bytes());
        out.extend_from_slice(&log_bytes);
        out.extend_from_slice(&cp_count.to_le_bytes());
        for (seq, port) in ports {
            out.extend_from_slice(&seq.to_le_bytes());
            out.extend_from_slice(&port.to_le_bytes());
        }

        let crc = crc32_ieee(&out[SHARD_SM_SNAP_HEADER_LEN..]);
        out[0..4].copy_from_slice(&SHARD_SM_SNAP_MAGIC);
        out[4..6].copy_from_slice(&SHARD_SM_SNAP_VERSION.to_le_bytes());
        // Preserve [0, 0] in out[6..8] at SM v1 so pre-#401 v1 followers can still install
        // snapshots from a v2 leader in a mixed-version group. Once SM >= v2 is activated
        // (all voters are v2), persist the active state-machine version in out[6..8].
        if self.log.state_machine_version() >= SHARD_SM_VERSION_V2 {
            out[6..8].copy_from_slice(&self.log.state_machine_version().to_le_bytes());
        }
        out[8..12].copy_from_slice(&crc.to_le_bytes());
        // out[12..16] reserved zero
        Ok(out)
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() < SHARD_SM_SNAP_HEADER_LEN + 8 {
            return Err(format!(
                "truncated shard state machine snapshot: {} bytes",
                bytes.len()
            ));
        }
        if bytes[0..4] != SHARD_SM_SNAP_MAGIC {
            return Err(format!(
                "invalid shard state machine snapshot magic: {:?}",
                &bytes[0..4]
            ));
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        if version != SHARD_SM_SNAP_VERSION {
            return Err(format!(
                "unsupported shard state machine snapshot version: {version}"
            ));
        }
        let snap_sm_version = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
        if snap_sm_version != 0
            && !(SHARD_SM_VERSION_V1..=self.supported_version).contains(&snap_sm_version)
        {
            return Err(format!(
                "unsupported shard state machine version in snapshot: {snap_sm_version}"
            ));
        }
        if bytes[12..16] != [0, 0, 0, 0] {
            return Err("non-zero reserved bytes in shard state machine snapshot header".into());
        }
        let expected_crc = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let payload = &bytes[SHARD_SM_SNAP_HEADER_LEN..];
        let actual_crc = crc32_ieee(payload);
        if actual_crc != expected_crc {
            return Err(format!(
                "shard state machine snapshot CRC mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            ));
        }

        let log_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
        let log_end = 4usize
            .checked_add(log_len)
            .ok_or_else(|| "shard snapshot log_len overflow".to_string())?;
        if log_end + 4 > payload.len() {
            return Err("shard state machine snapshot log payload truncated".into());
        }

        let mut restored =
            ShardLog::from_snapshot(&payload[4..log_end]).map_err(|e| e.to_string())?;
        // Header `snap_sm_version == 0` is a v1/legacy snapshot unless the payload carries
        // v2-only `manifest_owners` state. A replica never runs below its supported version:
        // a snapshot taken at a lower one holds nothing the higher one reads differently.
        let snap_sm_version = if snap_sm_version == 0 {
            if restored.has_manifest_owners() {
                if self.supported_version < SHARD_SM_VERSION_V2 {
                    return Err(format!(
                        "unsupported shard state machine version in snapshot: {SHARD_SM_VERSION_V2} (manifest_owners present)"
                    ));
                }
                SHARD_SM_VERSION_V2
            } else {
                SHARD_SM_VERSION_V1
            }
        } else {
            snap_sm_version
        };
        let restored_sm_version = snap_sm_version.max(self.supported_version);
        restored.set_state_machine_version(restored_sm_version);
        if restored.shard_id() != self.log.shard_id() {
            return Err(format!(
                "shard snapshot shard_id mismatch: expected {}, got {}",
                self.log.shard_id(),
                restored.shard_id()
            ));
        }

        let cp_count =
            u32::from_le_bytes(payload[log_end..log_end + 4].try_into().unwrap()) as usize;
        let cp_start = log_end + 4;
        let cp_bytes_len = cp_count
            .checked_mul(10)
            .ok_or_else(|| "shard snapshot control_ports count overflow".to_string())?;
        let cp_end = cp_start
            .checked_add(cp_bytes_len)
            .ok_or_else(|| "shard snapshot control_ports offset overflow".to_string())?;
        if cp_end != payload.len() {
            return Err(format!(
                "shard state machine snapshot control_ports length mismatch: expected {cp_end}, got {}",
                payload.len()
            ));
        }

        let mut restored_ports =
            HashMap::with_capacity_and_hasher(cp_count, FastBuildHasher::new());
        let mut prev_seq: Option<u64> = None;
        let (chunks, _) = payload[cp_start..cp_end].as_chunks::<10>();
        for chunk in chunks {
            let seq = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
            let port = u16::from_le_bytes(chunk[8..10].try_into().unwrap());
            if let Some(prev) = prev_seq
                && seq <= prev
            {
                return Err(format!(
                    "shard snapshot control_ports not strictly sorted/unique at seq {seq}"
                ));
            }
            prev_seq = Some(seq);
            let jid = JobId::new(restored.shard_id(), seq);
            if restored.job(jid).is_none() {
                return Err(format!(
                    "shard snapshot control_port references unknown job {jid:?}"
                ));
            }
            restored_ports.insert(seq, port);
        }

        self.log = restored;
        self.applied_sm_version
            .store(restored_sm_version, Ordering::Release);
        self.control_ports = restored_ports;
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
        let Some(expected_len) = count.checked_mul(JobCreateRequest::WIRE_LEN) else {
            return encode_err_reply("create batch count overflow");
        };
        if records_buf.len() != expected_len {
            return encode_err_reply("create batch payload length mismatch");
        }

        let reply_cap = count
            .checked_mul(11)
            .and_then(|n| 17usize.checked_add(n))
            .unwrap_or(17);
        let mut out = Vec::with_capacity(reply_cap);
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
        if body.len() < ExitRecord::WIRE_LEN + 1 {
            return encode_err_reply("invalid exit command length");
        }
        let rec = match ExitRecord::decode(&body[..ExitRecord::WIRE_LEN]) {
            Ok(r) => r,
            Err(e) => return encode_err_reply(&e.to_string()),
        };
        let result = match body[ExitRecord::WIRE_LEN] {
            0 => {
                if body.len() != ExitRecord::WIRE_LEN + 1 {
                    return encode_err_reply("invalid exit command length");
                }
                None
            }
            1 => {
                let expected = ExitRecord::WIRE_LEN + 1 + BlobId::WIRE_LEN;
                if body.len() != expected {
                    return encode_err_reply("invalid exit command length");
                }
                Some(BlobId::from_bytes(
                    body[ExitRecord::WIRE_LEN + 1..expected].try_into().unwrap(),
                ))
            }
            _ => return encode_err_reply("invalid exit result presence byte"),
        };
        match self.log.append_exit_with_result(active_term, rec, result) {
            Ok(outcome) => {
                if matches!(outcome, ExitOutcome::Recorded { .. }) {
                    self.control_ports.remove(&rec.job_id.sequence);
                }
                encode_exit_outcome(outcome)
            }
            Err(e) => encode_err_reply(&e.to_string()),
        }
    }

    fn apply_manifest_owner(&mut self, active_term: LeaderTerm, body: &[u8]) -> Vec<u8> {
        if body.len() != JobId::WIRE_LEN + 32 + 8 {
            return encode_err_reply("invalid manifest owner command length");
        }
        let (job, rest) = body.split_at(JobId::WIRE_LEN);
        let (manifest, incarnation) = rest.split_at(32);
        match self.log.record_manifest_owner(
            active_term,
            JobId::from_le_bytes(job.try_into().unwrap()),
            manifest.try_into().unwrap(),
            u64::from_le_bytes(incarnation.try_into().unwrap()),
        ) {
            Ok(_) => vec![REPLY_OK],
            Err(e) => encode_err_reply(&e.to_string()),
        }
    }

    fn apply_remove_manifest_owner(&mut self, active_term: LeaderTerm, body: &[u8]) -> Vec<u8> {
        if body.len() != 40 {
            return encode_err_reply("invalid remove manifest owner command length");
        }
        let tenant_id = u64::from_le_bytes(body[0..8].try_into().unwrap());
        let manifest: Digest = body[8..40].try_into().unwrap();
        match self
            .log
            .remove_manifest_owner(active_term, tenant_id, manifest)
        {
            Ok(removed) => vec![REPLY_OK, u8::from(removed)],
            Err(e) => encode_err_reply(&e.to_string()),
        }
    }

    /// Defense-in-depth handler for [`ShardCommand::SetStateMachineVersion`].
    ///
    /// Leaders serialize capability activation against membership changes and refuse to propose
    /// `version > supported_version` (or to admit/promote any replica with `supported_version <
    /// applied_sm_version`). If an unsupported version ever arrives here, refuse explicitly
    /// without mutating local state so the replica never silently accepts an unknown version.
    fn apply_set_sm_version(&mut self, body: &[u8]) -> Vec<u8> {
        if body.len() != 2 {
            return encode_err_reply("invalid set_sm_version command length");
        }
        let version = u16::from_le_bytes(body[0..2].try_into().unwrap());
        if version < SHARD_SM_VERSION_V1 || version > self.supported_version {
            return encode_err_reply(&format!(
                "unsupported shard state machine version: {version} (supported: 1..={})",
                self.supported_version
            ));
        }
        if version > self.log.state_machine_version() {
            self.log.set_state_machine_version(version);
            self.applied_sm_version.store(version, Ordering::Release);
        }
        vec![REPLY_OK]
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
            placed_at_unix_ms: 0,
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

        if job_id.shard != self.log.shard_id() {
            return encode_err_reply(
                &LogError::WrongShard {
                    expected: self.log.shard_id(),
                    got: job_id.shard,
                }
                .to_string(),
            );
        }
        let Some(intent) = self.log.open_move_intent(job_id) else {
            return encode_err_reply(&LogError::NoOpenMoveIntent(job_id).to_string());
        };
        let committed = PlacementRecord {
            record_version: RECORD_VERSION,
            kind: PlacementKind::Assigned,
            job_id,
            worker_id: target_worker_id,
            epoch,
            network_id: intent.network_id,
            egress_block,
            attempt,
            placed_at_unix_ms: 0,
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
            placed_at_unix_ms: 0,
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

struct VoterVersionState {
    versions: HashMap<NodeId, ShardStateMachineVersion>,
    last_probe: HashMap<NodeId, (Instant, bool)>,
}

/// High-level replicated request-log shard backed by [`RaftNode<ShardStateMachine>`].
///
/// After `RaftError::OutcomeUnknown` or `Timeout` the command may have applied. A create may be
/// resent as is: its `RequestId` returns the original `JobId` until the request's deadline and
/// is refused after it. An exit is deduplicated by `JobId`. A placement or move is fenced by
/// its epoch, so a resend of one that did apply is refused as stale: read the placement back
/// before deciding it failed.
pub struct ReplicatedShardLog {
    shard_id: ShardId,
    supported_version: ShardStateMachineVersion,
    applied_sm_version: Arc<AtomicU16>,
    voter_versions: Mutex<VoterVersionState>,
    /// Serializes `SetStateMachineVersion` activation against membership changes
    /// (`add_learner` / `promote_learner`) so a concurrent membership change cannot
    /// interleave between checking `effective_version()` and proposing an upgrade.
    upgrade_gate: Mutex<()>,
    peer_mtls: Option<RaftPeerMtlsConfig>,
    node: RaftNode<ShardStateMachine>,
}

impl ReplicatedShardLog {
    /// Pre-bind an ephemeral loopback listener for a `ReplicatedShardLog` replica.
    pub fn bind_ephemeral() -> Result<BoundRaftNode<ShardStateMachine>, RaftError> {
        BoundRaftNode::bind_ephemeral()
    }

    /// Pre-bind an ephemeral loopback listener with peer mTLS 1.3 enabled for a
    /// `ReplicatedShardLog` replica.
    pub fn bind_ephemeral_with_mtls(
        mtls: RaftPeerMtlsConfig,
    ) -> Result<BoundRaftNode<ShardStateMachine>, RaftError> {
        BoundRaftNode::bind_ephemeral_with_mtls(mtls)
    }

    /// Pre-bind a specific socket address with peer mTLS 1.3 enabled for a
    /// `ReplicatedShardLog` replica.
    pub fn bind_with_mtls(
        bind_addr: SocketAddr,
        mtls: RaftPeerMtlsConfig,
    ) -> Result<BoundRaftNode<ShardStateMachine>, RaftError> {
        BoundRaftNode::bind_with_mtls(bind_addr, mtls)
    }

    /// Spawn a replicated shard replica for `shard_id` advertising [`CURRENT_SHARD_SM_VERSION`].
    pub fn spawn(
        shard_id: ShardId,
        config: RaftConfig,
        bound: Option<BoundRaftNode<ShardStateMachine>>,
    ) -> Result<Self, RaftError> {
        Self::spawn_with_version(shard_id, config, bound, CURRENT_SHARD_SM_VERSION)
    }

    /// Spawn a replicated shard replica with an explicit binary `supported_version`.
    ///
    /// The state machine starts at `supported_version`, whatever the size of the group, so
    /// every voter of a group must support the same version: a group is not run with
    /// replicas of different versions. [`Self::add_learner`] and [`Self::promote_learner`]
    /// refuse a replica that reports less; nothing checks what a replica is then started with.
    pub fn spawn_with_version(
        shard_id: ShardId,
        config: RaftConfig,
        bound: Option<BoundRaftNode<ShardStateMachine>>,
        supported_version: ShardStateMachineVersion,
    ) -> Result<Self, RaftError> {
        let supported = supported_version.clamp(SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION);
        if let Some(ref b) = bound {
            set_local_capability_version(b.addr, supported);
        }
        let self_id = config.node_id;
        let peer_mtls = config
            .peer_mtls
            .clone()
            .or_else(|| bound.as_ref().and_then(|b| b.mtls_config().cloned()));
        let applied_sm_version = Arc::new(AtomicU16::new(supported));
        let sm = ShardStateMachine::with_versions_and_tracker(
            shard_id,
            supported,
            supported,
            Arc::clone(&applied_sm_version),
        );
        let node = RaftNode::spawn(config, sm, bound)?;
        set_local_capability_version(node.local_addr(), supported);
        let mut versions = HashMap::new();
        versions.insert(self_id, supported);
        Ok(Self {
            shard_id,
            supported_version: supported,
            applied_sm_version,
            voter_versions: Mutex::new(VoterVersionState {
                versions,
                last_probe: HashMap::new(),
            }),
            upgrade_gate: Mutex::new(()),
            peer_mtls,
            node,
        })
    }

    /// Highest state-machine version supported by this replica's binary.
    pub fn supported_version(&self) -> ShardStateMachineVersion {
        self.supported_version
    }

    /// Record the reported state-machine version for voter `node_id`.
    pub fn report_voter_version(&self, node_id: NodeId, version: ShardStateMachineVersion) {
        let clamped = version.clamp(SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION);
        let mut state = self
            .voter_versions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        state.versions.insert(node_id, clamped);
        state.last_probe.insert(node_id, (Instant::now(), true));
    }

    /// Probe voter `node_id`'s `"RVSC"` RPC endpoint for its [`ShardCapabilities`] and record its
    /// reported `supported_version`. Unreachable or N-1 peers fail closed to
    /// [`SHARD_SM_VERSION_V1`].
    pub fn probe_voter_capabilities(
        &self,
        node_id: NodeId,
        rpc_addr: SocketAddr,
        timeout: Duration,
    ) -> ShardCapabilities {
        let caps = crate::server::probe_shard_capabilities(rpc_addr, timeout);
        self.report_voter_version(node_id, caps.supported_version);
        caps
    }

    /// Probe any voter whose cached capability is below `self.supported_version` over its Raft
    /// peer listener (`"RVCP"`), respecting short retry backoffs so unreachable peers never
    /// stall repeated checks.
    fn refresh_voter_capabilities(&self, membership: &crate::raft::wire::ClusterConfig) {
        let self_id = self.node.node_id();
        let now = Instant::now();
        let mut to_probe: Vec<(NodeId, SocketAddr)> = Vec::new();
        {
            let state = self
                .voter_versions
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for &voter_id in &membership.voters {
                if voter_id == self_id {
                    continue;
                }
                if state
                    .versions
                    .get(&voter_id)
                    .copied()
                    .is_some_and(|v| v >= self.supported_version)
                {
                    continue;
                }
                if let Some(&(last, reachable)) = state.last_probe.get(&voter_id) {
                    let retry_after = if reachable {
                        PEER_CAP_RETRY_REACHABLE
                    } else {
                        PEER_CAP_RETRY_UNREACHABLE
                    };
                    if now.saturating_duration_since(last) < retry_after {
                        continue;
                    }
                }
                if let Some(addr) = membership.addr_of(voter_id) {
                    to_probe.push((voter_id, addr));
                }
            }
        }
        if to_probe.is_empty() {
            return;
        }
        let mut results = Vec::with_capacity(to_probe.len());
        for (voter_id, addr) in to_probe {
            let probed = probe_peer_capability_with_mtls(
                addr,
                PEER_CAP_PROBE_TIMEOUT,
                self.peer_mtls.as_ref(),
            );
            results.push((voter_id, probed));
        }
        let probed_at = Instant::now();
        let mut state = self
            .voter_versions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for (voter_id, probed) in results {
            match probed {
                Some(v) => {
                    let clamped = v.clamp(SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION);
                    state.versions.insert(voter_id, clamped);
                    state.last_probe.insert(voter_id, (probed_at, true));
                }
                None => {
                    state.last_probe.insert(voter_id, (probed_at, false));
                }
            }
        }
    }

    /// Resolve a target replica's supported state-machine version for membership admission.
    ///
    /// Probes `addr` over the Raft transport (`"RVCP"`) if the cached version is missing or
    /// below `required`. Fails closed to [`SHARD_SM_VERSION_V1`] if unreachable or unsupported.
    fn resolve_node_capability(
        &self,
        node_id: NodeId,
        addr: Option<SocketAddr>,
        required: ShardStateMachineVersion,
    ) -> ShardStateMachineVersion {
        let cached = {
            let state = self
                .voter_versions
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            state.versions.get(&node_id).copied()
        };
        if let Some(v) = cached
            && v >= required
        {
            return v;
        }
        if let Some(peer_addr) = addr {
            let probed = probe_peer_capability_with_mtls(
                peer_addr,
                PEER_CAP_PROBE_TIMEOUT,
                self.peer_mtls.as_ref(),
            );
            let now = Instant::now();
            let mut state = self
                .voter_versions
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match probed {
                Some(v) => {
                    let clamped = v.clamp(SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION);
                    state.versions.insert(node_id, clamped);
                    state.last_probe.insert(node_id, (now, true));
                    return clamped;
                }
                None => {
                    state.last_probe.insert(node_id, (now, false));
                    return SHARD_SM_VERSION_V1;
                }
            }
        }
        cached.unwrap_or(SHARD_SM_VERSION_V1)
    }

    /// Compute the shard's effective state-machine version as
    /// `max(applied_sm_version, min_voter_version)` (clamped to `self.supported_version`).
    ///
    /// Once [`ShardCommand::SetStateMachineVersion`] has committed and applied on the Raft
    /// state machine (`applied_sm_version >= V2`), the committed version is durable across
    /// leader failover and restart and never regresses to `V1`, because membership changes
    /// refuse to admit or promote any replica with `supported_version < applied_sm_version`.
    pub fn effective_version(&self) -> ShardStateMachineVersion {
        let applied = self
            .applied_sm_version
            .load(Ordering::Acquire)
            .clamp(SHARD_SM_VERSION_V1, self.supported_version);
        if applied >= self.supported_version {
            return applied;
        }
        let Ok(membership) = self.node.membership() else {
            return applied;
        };
        if membership.voters.is_empty() {
            return self.supported_version;
        }
        self.refresh_voter_capabilities(&membership);
        let state = self
            .voter_versions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let voter_min = membership
            .voters
            .iter()
            .map(|voter_id| {
                state
                    .versions
                    .get(voter_id)
                    .copied()
                    .unwrap_or(SHARD_SM_VERSION_V1)
            })
            .min()
            .unwrap_or(SHARD_SM_VERSION_V1);
        applied.max(voter_min).min(self.supported_version)
    }

    /// Return this replica's supported and effective state-machine capabilities.
    pub fn capabilities(&self) -> ShardCapabilities {
        ShardCapabilities {
            supported_version: self.supported_version,
            effective_version: self.effective_version(),
        }
    }

    /// Return the state-machine version currently applied on this replica's [`ShardStateMachine`].
    pub fn applied_state_machine_version(&self) -> Result<ShardStateMachineVersion, RaftError> {
        self.node.query_state(|sm| sm.state_machine_version())
    }

    /// If `effective_version()` is higher than this replica's applied state-machine version,
    /// replicate [`ShardCommand::SetStateMachineVersion`] under `upgrade_gate` so every replica
    /// transitions deterministically at the same Raft log index without racing membership
    /// changes.
    pub fn ensure_effective_version_activated(
        &self,
    ) -> Result<ShardStateMachineVersion, RaftError> {
        let fast_applied = self
            .applied_sm_version
            .load(Ordering::Acquire)
            .clamp(SHARD_SM_VERSION_V1, self.supported_version);
        if fast_applied >= self.supported_version {
            return Ok(fast_applied);
        }
        let _gate = self.upgrade_gate.lock().unwrap_or_else(|p| p.into_inner());
        let eff = self.effective_version();
        let applied = self.applied_state_machine_version()?;
        if eff > applied {
            let payload = ShardCommand::SetStateMachineVersion { version: eff }.encode()?;
            let receipt = self.node.propose(payload)?;
            check_ok_reply(&receipt.response)?;
            return Ok(eff);
        }
        Ok(eff.max(applied).min(self.supported_version))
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

    fn propose_in_term(
        &self,
        payload: Vec<u8>,
        expected_term: Option<LeaderTerm>,
    ) -> Result<CommitReceipt, RaftError> {
        match expected_term {
            Some(term) => self
                .node
                .submit_batch(vec![payload], term)?
                .wait()?
                .pop()
                .ok_or(RaftError::NodeStopped),
            None => self.node.propose(payload),
        }
    }

    /// Replicate and apply a batch of [`JobCreateRequest`]s evaluated at `now_unix_ms`.
    pub fn append_creates(
        &self,
        now_unix_ms: u64,
        requests: Vec<JobCreateRequest>,
    ) -> Result<CreateBatchOutcome, RaftError> {
        self.append_creates_in_term(None, now_unix_ms, requests)
    }

    /// Replicate and apply a batch of [`JobCreateRequest`]s, rejecting pre-append with
    /// [`RaftError::StaleLeaderTerm`] if `expected_term` is `Some` and does not match the
    /// leader's Raft term on the actor thread.
    pub fn append_creates_in_term(
        &self,
        expected_term: Option<LeaderTerm>,
        now_unix_ms: u64,
        requests: Vec<JobCreateRequest>,
    ) -> Result<CreateBatchOutcome, RaftError> {
        let payload = ShardCommand::CreateBatch {
            now_unix_ms,
            requests,
        }
        .encode()?;
        let receipt = self.propose_in_term(payload, expected_term)?;
        decode_create_batch_reply(receipt.index, receipt.term, &receipt.response)
    }

    /// Replicate and apply a pre-packed 256B/record create batch with an explicit timeout.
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
        self.append_placement_in_term(None, record)
    }

    /// Replicate and apply a [`PlacementRecord`], rejecting pre-append with
    /// [`RaftError::StaleLeaderTerm`] if `expected_term` is `Some` and does not match the
    /// leader's Raft term on the actor thread.
    pub fn append_placement_in_term(
        &self,
        expected_term: Option<LeaderTerm>,
        record: PlacementRecord,
    ) -> Result<PlacementOutcome, RaftError> {
        let payload = ShardCommand::Placement(record).encode()?;
        let receipt = self.propose_in_term(payload, expected_term)?;
        decode_placement_reply(&receipt.response)
    }

    /// Replicate and apply an [`ExitRecord`].
    ///
    /// When `effective_version() < SHARD_SM_VERSION_V2`, an [`ExitReason::Moved`] exit is
    /// validated via a linearizable read and returns [`ExitOutcome::NonTerminalMoved`] (or
    /// `Deduplicated` / validation error) without proposing to Raft, matching v1 replicas
    /// bit-for-bit and preventing mixed-version divergence.
    pub fn append_exit(&self, record: ExitRecord) -> Result<ExitOutcome, RaftError> {
        self.append_exit_with_result(record, None)
    }

    /// Replicate and apply an [`ExitRecord`] together with an optional result blob.
    pub fn append_exit_with_result(
        &self,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<ExitOutcome, RaftError> {
        self.append_exit_with_result_in_term(None, record, result)
    }

    /// Replicate and apply an [`ExitRecord`] together with an optional result blob, rejecting
    /// pre-append with [`RaftError::StaleLeaderTerm`] if `expected_term` is `Some` and does
    /// not match the leader's Raft term on the actor thread.
    pub fn append_exit_with_result_in_term(
        &self,
        expected_term: Option<LeaderTerm>,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<ExitOutcome, RaftError> {
        if record.reason == ExitReason::Moved {
            let eff = self.ensure_effective_version_activated()?;
            if eff < SHARD_SM_VERSION_V2 {
                return self
                    .node
                    .linearizable_query(move |sm| {
                        sm.shard_log()
                            .validate_non_terminal_moved_exit(record, result)
                    })?
                    .map_err(|e| RaftError::StateMachine(e.to_string()));
            }
        }
        let payload = ShardCommand::Exit { record, result }.encode()?;
        let receipt = self.propose_in_term(payload, expected_term)?;
        decode_exit_reply(&receipt.response)
    }

    /// Replicate that `manifest` is a snapshot of `job_id`, owned by the job's tenant.
    ///
    /// Refused before proposing to Raft whenever `effective_version() < SHARD_SM_VERSION_V2`.
    pub fn record_manifest_owner(
        &self,
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    ) -> Result<(), RaftError> {
        let eff = self.ensure_effective_version_activated()?;
        if eff < SHARD_SM_VERSION_V2 {
            return Err(RaftError::StateMachine(
                LogError::UnsupportedCapability {
                    feature: "record_manifest_owner",
                    required: SHARD_SM_VERSION_V2,
                    effective: eff,
                }
                .to_string(),
            ));
        }
        let payload = ShardCommand::ManifestOwner {
            job_id,
            manifest,
            capture_incarnation,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        check_ok_reply(&receipt.response).map(|_| ())
    }

    /// Replicate removal of `(tenant_id, manifest)` ownership and clearing of matching
    /// `last_snapshot` pointers on `tenant_id`'s jobs.
    ///
    /// Refused before proposing to Raft whenever `effective_version() < SHARD_SM_VERSION_V2`.
    pub fn remove_manifest_owner(
        &self,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<bool, RaftError> {
        let eff = self.ensure_effective_version_activated()?;
        if eff < SHARD_SM_VERSION_V2 {
            return Err(RaftError::StateMachine(
                LogError::UnsupportedCapability {
                    feature: "remove_manifest_owner",
                    required: SHARD_SM_VERSION_V2,
                    effective: eff,
                }
                .to_string(),
            ));
        }
        let payload = ShardCommand::RemoveManifestOwner {
            tenant_id,
            manifest,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        let body = check_ok_reply(&receipt.response)?;
        if body.len() != 1 {
            return Err(RaftError::Wire(
                "invalid remove_manifest_owner reply length".into(),
            ));
        }
        Ok(body[0] != 0)
    }

    /// Linearizable check that `manifest` is a recorded snapshot of one of `tenant_id`'s jobs.
    pub fn manifest_owned(&self, tenant_id: TenantId, manifest: Digest) -> Result<bool, RaftError> {
        self.node
            .linearizable_query(move |sm| sm.log.manifest_owned(tenant_id, &manifest))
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

    /// Linearizable query returning manifest/spec/result blob roots for every live job,
    /// stopped job with a snapshot, job with a recorded result, and owner-recorded snapshot manifest.
    pub fn live_job_roots(&self) -> Result<Vec<LiveJobRoot>, RaftError> {
        self.node.linearizable_query(|sm| {
            let mut roots = sm.log.live_job_roots();
            roots.sort_unstable_by_key(|r| (r.job_id, r.manifest_blob, r.spec_blob, r.result_blob));
            roots
        })
    }

    /// Add a learner replica. Once the shard has activated `applied_sm_version >= V2`, refuses
    /// any target whose discovered/reported `supported_version < applied_sm_version` (fail-closed
    /// if unknown) with [`LogError::UnsupportedCapability`].
    pub fn add_learner(&self, node_id: NodeId, addr: SocketAddr) -> Result<u64, RaftError> {
        let _gate = self.upgrade_gate.lock().unwrap_or_else(|p| p.into_inner());
        let applied = self.applied_state_machine_version()?;
        if applied >= SHARD_SM_VERSION_V2 {
            let target_ver = self.resolve_node_capability(node_id, Some(addr), applied);
            if target_ver < applied {
                return Err(RaftError::StateMachine(
                    LogError::UnsupportedCapability {
                        feature: "add_learner",
                        required: applied,
                        effective: target_ver,
                    }
                    .to_string(),
                ));
            }
        }
        self.node.add_learner(node_id, addr)
    }

    /// Promote a learner to voter. Once the shard has activated `applied_sm_version >= V2`,
    /// refuses any target whose discovered/reported `supported_version < applied_sm_version`
    /// (fail-closed if unknown) with [`LogError::UnsupportedCapability`].
    pub fn promote_learner(&self, node_id: NodeId) -> Result<u64, RaftError> {
        let _gate = self.upgrade_gate.lock().unwrap_or_else(|p| p.into_inner());
        let applied = self.applied_state_machine_version()?;
        if applied >= SHARD_SM_VERSION_V2 {
            let addr = self.node.membership().ok().and_then(|m| m.addr_of(node_id));
            let target_ver = self.resolve_node_capability(node_id, addr, applied);
            if target_ver < applied {
                return Err(RaftError::StateMachine(
                    LogError::UnsupportedCapability {
                        feature: "promote_learner",
                        required: applied,
                        effective: target_ver,
                    }
                    .to_string(),
                ));
            }
        }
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

    /// Look up the replicated control port recorded on `MoveCommit` for `job_id` locally.
    pub fn control_port(&self, job_id: JobId) -> Result<Option<u16>, RaftError> {
        self.node.query_state(move |sm| sm.control_port(job_id))
    }

    /// Linearizable lookup of the replicated control port recorded on `MoveCommit` for `job_id`.
    pub fn read_control_port(&self, job_id: JobId) -> Result<Option<u16>, RaftError> {
        self.node
            .linearizable_query(move |sm| sm.control_port(job_id))
    }

    /// Materialize a local consistent [`ShardLog`] snapshot of this replica's applied state.
    pub fn snapshot_state(&self) -> Result<ShardLog, RaftError> {
        let bytes = self
            .node
            .query_state(|sm| sm.shard_log().encode_snapshot().map_err(|e| e.to_string()))?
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

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::{
        AffinityHint, BlobTag, CreateFlags, CreateMode, JobKind, JobTier, PreemptionOutcome,
    };

    fn make_req(shard: ShardId, seq: u64) -> JobCreateRequest {
        let mut request_id = [0u8; 16];
        request_id[0..2].copy_from_slice(&shard.to_le_bytes());
        request_id[2..10].copy_from_slice(&seq.to_le_bytes());
        JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag(0),
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 1,
            request_id,
            manifest_digest: [0u8; 32],
            spec_digest: [0u8; 32],
            cpu_millis: 1000,
            memory_mib: 512,
            deadline_unix_ms: 1_000_000,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            policy_id: 1,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        }
    }

    #[test]
    fn shard_sm_preserves_control_ports_rejects_wrong_shard_and_validates_move_commit() {
        let mut sm = ShardStateMachine::new(7);
        let create_cmd = ShardCommand::CreateBatch {
            now_unix_ms: 1000,
            requests: vec![make_req(7, 1)],
        }
        .encode()
        .unwrap();
        let resp = sm.apply(1, LeaderTerm(1), &create_cmd);
        let outcome = decode_create_batch_reply(1, LeaderTerm(1), &resp).unwrap();
        assert_eq!(outcome.created_count, 1);

        let job = JobId::new(7, 1);
        let place_cmd = ShardCommand::Placement(PlacementRecord::assigned(
            job,
            10,
            Attempt(1),
            PlacementEpoch(1),
            42,
            100,
            1_000,
        ))
        .encode()
        .unwrap();
        decode_placement_reply(&sm.apply(2, LeaderTerm(1), &place_cmd)).unwrap();

        // MoveCommit without an open MoveIntent MUST fail with NoOpenMoveIntent.
        let bad_commit = ShardCommand::MoveCommit {
            job_id: job,
            target_worker_id: 20,
            attempt: Attempt(2),
            epoch: PlacementEpoch(2),
            egress_block: 200,
            control_port: 9090,
        }
        .encode()
        .unwrap();
        let err = decode_placement_reply(&sm.apply(3, LeaderTerm(1), &bad_commit))
            .expect_err("move_commit without open intent must fail");
        assert!(
            matches!(err, RaftError::StateMachine(ref s) if s.contains("no open move intent")),
            "unexpected error: {err:?}"
        );
        assert_eq!(sm.control_port(job), None);

        // Open MoveIntent -> leader takeover Noop in term 2 MUST abort open MoveIntent!
        let begin_cmd = ShardCommand::MoveBegin {
            job_id: job,
            source_worker_id: 10,
            target_worker_id: 20,
            attempt: Attempt(2),
            epoch: PlacementEpoch(2),
        }
        .encode()
        .unwrap();
        decode_placement_reply(&sm.apply(4, LeaderTerm(1), &begin_cmd)).unwrap();
        assert!(sm.shard_log().open_move_intent(job).is_some());

        sm.on_leader_noop(LeaderTerm(2));
        assert_eq!(sm.shard_log().leader_term(), LeaderTerm(2));
        assert!(
            sm.shard_log().open_move_intent(job).is_none(),
            "on_leader_noop must abort stale open MoveIntent on leader takeover"
        );

        // Now begin & commit move cleanly in term 2 -> control_port must survive snapshot!
        let begin2 = ShardCommand::MoveBegin {
            job_id: job,
            source_worker_id: 10,
            target_worker_id: 30,
            attempt: Attempt(3),
            epoch: PlacementEpoch(3),
        }
        .encode()
        .unwrap();
        decode_placement_reply(&sm.apply(5, LeaderTerm(2), &begin2)).unwrap();

        let commit2 = ShardCommand::MoveCommit {
            job_id: job,
            target_worker_id: 30,
            attempt: Attempt(3),
            epoch: PlacementEpoch(3),
            egress_block: 300,
            control_port: 8443,
        }
        .encode()
        .unwrap();
        decode_placement_reply(&sm.apply(6, LeaderTerm(2), &commit2)).unwrap();
        assert_eq!(sm.control_port(job), Some(8443));

        let snap = sm.encode_snapshot().expect("encode snap");

        // Restoring into same shard preserves control_ports.
        let mut sm_same = ShardStateMachine::new(7);
        sm_same.restore_snapshot(&snap).expect("restore same shard");
        assert_eq!(sm_same.control_port(job), Some(8443));
        assert_eq!(sm_same.shard_log().placement(job).unwrap().worker_id, 30);

        // Restoring into a DIFFERENT shard MUST fail with shard_id mismatch.
        let mut sm_other = ShardStateMachine::new(9);
        let mismatch = sm_other
            .restore_snapshot(&snap)
            .expect_err("must reject wrong shard_id");
        assert!(mismatch.contains("shard_id mismatch"), "got: {mismatch}");

        // Overflowing create batch count must return error without panicking.
        let mut bad_create = vec![CMD_CREATE_BATCH];
        bad_create.extend_from_slice(&1000u64.to_le_bytes());
        bad_create.extend_from_slice(&u32::MAX.to_le_bytes());
        let resp = sm.apply(7, LeaderTerm(2), &bad_create);
        assert!(decode_create_batch_reply(7, LeaderTerm(2), &resp).is_err());
    }

    #[test]
    fn shard_sm_replicates_manifest_owners_through_apply_and_snapshot() {
        let mut sm = ShardStateMachine::new(7);
        let create = ShardCommand::CreateBatch {
            now_unix_ms: 1000,
            requests: vec![make_req(7, 1)],
        }
        .encode()
        .unwrap();
        sm.apply(1, LeaderTerm(1), &create);

        let owner = |seq| {
            ShardCommand::ManifestOwner {
                job_id: JobId::new(7, seq),
                manifest: [0xA1; 32],
                capture_incarnation: 1,
            }
            .encode()
            .unwrap()
        };
        check_ok_reply(&sm.apply(2, LeaderTerm(1), &owner(1))).unwrap();
        assert!(check_ok_reply(&sm.apply(3, LeaderTerm(1), &owner(2))).is_err());
        assert!(check_ok_reply(&sm.apply(4, LeaderTerm(1), &owner(1)[..20])).is_err());
        assert!(sm.shard_log().manifest_owned(1, &[0xA1; 32]));
        assert!(!sm.shard_log().manifest_owned(2, &[0xA1; 32]));

        let job = JobId::new(7, 1);
        let term = LeaderTerm(1);
        let old_owner = owner(1);
        let reply = sm.apply(5, term, &old_owner[..old_owner.len() - 8]);
        assert!(
            check_ok_reply(&reply)
                .unwrap_err()
                .to_string()
                .contains("invalid manifest owner command length")
        );

        sm.log
            .append_placement(
                term,
                PlacementRecord::assigned(job, 10, Attempt(1), PlacementEpoch(1), 0, 0, 1000),
            )
            .unwrap();
        sm.log
            .append_exit(
                term,
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: job,
                    worker_id: 10,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: 2000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .unwrap();
        let resume = JobCreateRequest {
            job_id: job,
            blob_tag: BlobTag::new(
                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                rvisor_protocol::BlobClass::Index,
            ),
            manifest_digest: [0xA1; 32],
            flags: CreateFlags::new(
                CreateMode::Resume,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            ..make_req(7, 2)
        };
        sm.log.append_create(term, resume, 2001).unwrap();

        let capture = |manifest, capture_incarnation| {
            ShardCommand::ManifestOwner {
                job_id: job,
                manifest,
                capture_incarnation,
            }
            .encode()
            .unwrap()
        };
        let late = [0xAF; 32];
        check_ok_reply(&sm.apply(6, term, &capture(late, 1))).unwrap();
        let mut follower = ShardStateMachine::new(7);
        follower
            .restore_snapshot(&sm.encode_snapshot().unwrap())
            .unwrap();
        for replica in [&sm, &follower] {
            let log = replica.shard_log();
            assert!(log.manifest_owned(1, &[0xA1; 32]));
            assert!(!log.manifest_owned(2, &[0xA1; 32]));
            assert!(log.manifest_owned(1, &late));
            let entry = log.job(job).unwrap();
            assert_eq!(
                (
                    entry.incarnation,
                    entry.last_snapshot,
                    entry.last_snapshot_incarnation
                ),
                (2, Some([0xA1; 32]), 1)
            );
        }
        let current = [0xB2; 32];
        check_ok_reply(&follower.apply(7, term, &capture(current, 2))).unwrap();
        check_ok_reply(&follower.apply(8, term, &capture([0xCE; 32], 1))).unwrap();
        let entry = follower.shard_log().job(job).unwrap();
        assert_eq!(
            (entry.last_snapshot, entry.last_snapshot_incarnation),
            (Some(current), 2)
        );
        assert!(follower.shard_log().manifest_owned(1, &[0xCE; 32]));
    }

    #[test]
    fn shard_sm_create_that_claims_its_manifest_owns_it_as_the_batch_is_applied() {
        let manifest = [0xB1; 32];
        let claim = JobCreateRequest {
            blob_tag: BlobTag::new(
                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                rvisor_protocol::BlobClass::Index,
            ),
            manifest_digest: manifest,
            flags: make_req(7, 2).flags.with_claims_manifest(true),
            ..make_req(7, 2)
        };
        let batch = ShardCommand::CreateBatch {
            now_unix_ms: 1000,
            requests: vec![make_req(7, 1), claim],
        }
        .encode()
        .unwrap();
        let apply = |sm: &mut ShardStateMachine, index| {
            let reply = sm.apply(index, LeaderTerm(1), &batch);
            let made = decode_create_batch_reply(index, LeaderTerm(1), &reply).unwrap();
            (
                made.created_count,
                made.deduplicated_count,
                made.error_count,
            )
        };

        let mut sm = ShardStateMachine::new(7);
        assert_eq!(apply(&mut sm, 1), (2, 0, 0));
        assert!(sm.shard_log().manifest_owned(1, &manifest));
        let other = sm.shard_log().job(JobId::new(7, 1)).unwrap();
        assert_eq!(other.last_snapshot, None);

        let mut follower = ShardStateMachine::new(7);
        follower
            .restore_snapshot(&sm.encode_snapshot().unwrap())
            .unwrap();
        assert!(follower.shard_log().manifest_owned(1, &manifest));

        // The tenant deletes it; the batch again is two deduplicated creates and claims nothing.
        let remove = ShardCommand::RemoveManifestOwner {
            tenant_id: 1,
            manifest,
        }
        .encode()
        .unwrap();
        sm.apply(2, LeaderTerm(1), &remove);
        assert!(!sm.shard_log().manifest_owned(1, &manifest));
        assert_eq!(apply(&mut sm, 3), (0, 2, 0));
        assert!(!sm.shard_log().manifest_owned(1, &manifest));

        // The owner set is v2 state: a v1 shard refuses the claiming create and makes the other.
        let mut v1 = ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V2, SHARD_SM_VERSION_V1);
        assert_eq!(apply(&mut v1, 1), (1, 0, 1));
        assert!(!v1.shard_log().manifest_owned(1, &manifest));
        assert!(v1.shard_log().job(JobId::new(7, 2)).is_none());
    }

    #[test]
    fn shard_sm_version_gating_and_snapshot_header_compatibility() {
        // Start a v2-capable SM at effective version V1 (mixed-version cluster state).
        let mut sm = ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V2, SHARD_SM_VERSION_V1);
        assert_eq!(sm.state_machine_version(), SHARD_SM_VERSION_V1);

        let create = ShardCommand::CreateBatch {
            now_unix_ms: 1000,
            requests: vec![make_req(7, 1)],
        }
        .encode()
        .unwrap();
        sm.apply(1, LeaderTerm(1), &create);
        let job = JobId::new(7, 1);
        let place = ShardCommand::Placement(PlacementRecord::assigned(
            job,
            10,
            Attempt(1),
            PlacementEpoch(1),
            1,
            2,
            1_000,
        ))
        .encode()
        .unwrap();
        decode_placement_reply(&sm.apply(2, LeaderTerm(1), &place)).unwrap();

        // At V1, ManifestOwner is refused during apply as well, and ExitReason::Moved without
        // move intent returns NonTerminalMoved.
        let owner_cmd = ShardCommand::ManifestOwner {
            job_id: job,
            manifest: [0xE1; 32],
            capture_incarnation: 1,
        }
        .encode()
        .unwrap();
        assert!(check_ok_reply(&sm.apply(3, LeaderTerm(1), &owner_cmd)).is_err());
        assert!(!sm.shard_log().manifest_owned(1, &[0xE1; 32]));

        let moved_rec = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: job,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 2000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let moved_cmd = ShardCommand::Exit {
            record: moved_rec,
            result: None,
        }
        .encode()
        .unwrap();
        assert_eq!(
            decode_exit_reply(&sm.apply(4, LeaderTerm(1), &moved_cmd)).unwrap(),
            ExitOutcome::NonTerminalMoved { record: moved_rec }
        );

        // Snapshot at V1 keeps header bytes[6..8] == [0, 0] so v1 followers can install it.
        let snap_v1 = sm.encode_snapshot().unwrap();
        assert_eq!(&snap_v1[6..8], &[0, 0]);
        let mut v1_follower =
            ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V1, SHARD_SM_VERSION_V1);
        v1_follower.restore_snapshot(&snap_v1).unwrap();
        assert_eq!(v1_follower.state_machine_version(), SHARD_SM_VERSION_V1);

        // Activate V2 deterministically via SetStateMachineVersion.
        let set_v2 = ShardCommand::SetStateMachineVersion {
            version: SHARD_SM_VERSION_V2,
        }
        .encode()
        .unwrap();
        check_ok_reply(&sm.apply(5, LeaderTerm(1), &set_v2)).unwrap();
        assert_eq!(sm.state_machine_version(), SHARD_SM_VERSION_V2);

        // Now ManifestOwner and stop exit succeed, and snapshot preserves V2.
        check_ok_reply(&sm.apply(6, LeaderTerm(1), &owner_cmd)).unwrap();
        assert!(sm.shard_log().manifest_owned(1, &[0xE1; 32]));
        assert!(matches!(
            decode_exit_reply(&sm.apply(7, LeaderTerm(1), &moved_cmd)).unwrap(),
            ExitOutcome::Recorded { .. }
        ));

        let snap_v2 = sm.encode_snapshot().unwrap();
        assert_eq!(&snap_v2[6..8], &SHARD_SM_VERSION_V2.to_le_bytes());
        let mut restarted =
            ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V2, SHARD_SM_VERSION_V1);
        restarted.restore_snapshot(&snap_v2).unwrap();
        assert_eq!(restarted.state_machine_version(), SHARD_SM_VERSION_V2);
        assert!(restarted.shard_log().manifest_owned(1, &[0xE1; 32]));
    }

    #[test]
    fn a_replica_restores_a_snapshot_at_no_less_than_its_supported_version() {
        // Produce a V1 snapshot (header bytes[6..8] == [0, 0], no manifest_owners).
        let mut v1_sm =
            ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V2, SHARD_SM_VERSION_V1);
        let create = ShardCommand::CreateBatch {
            now_unix_ms: 1000,
            requests: vec![make_req(7, 1)],
        }
        .encode()
        .unwrap();
        v1_sm.apply(1, LeaderTerm(1), &create);
        let snap_v1 = v1_sm.encode_snapshot().unwrap();
        assert_eq!(&snap_v1[6..8], &[0, 0]);

        // A replica that supports V2 restores it at V2, wherever it was before.
        for before in [SHARD_SM_VERSION_V1, SHARD_SM_VERSION_V2] {
            let mut v2_replica = ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V2, before);
            v2_replica.restore_snapshot(&snap_v1).unwrap();
            assert_eq!(v2_replica.state_machine_version(), SHARD_SM_VERSION_V2);
            assert_eq!(
                v2_replica.applied_sm_version.load(Ordering::Acquire),
                SHARD_SM_VERSION_V2
            );
            assert!(v2_replica.shard_log().job(JobId::new(7, 1)).is_some());
        }

        // If a legacy snap_sm_version==0 snapshot carries v2-only manifest_owners payload,
        // restoring it on a V2 replica yields V2, while a V1 replica refuses it.
        let mut v2_with_owners = ShardStateMachine::new(7);
        v2_with_owners.apply(1, LeaderTerm(1), &create);
        let owner_cmd = ShardCommand::ManifestOwner {
            job_id: JobId::new(7, 1),
            manifest: [0xF2; 32],
            capture_incarnation: 1,
        }
        .encode()
        .unwrap();
        check_ok_reply(&v2_with_owners.apply(2, LeaderTerm(1), &owner_cmd)).unwrap();
        let mut legacy_v2_snap = v2_with_owners.encode_snapshot().unwrap();
        legacy_v2_snap[6..8].copy_from_slice(&[0, 0]);

        let mut target_v2 =
            ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V2, SHARD_SM_VERSION_V1);
        target_v2.restore_snapshot(&legacy_v2_snap).unwrap();
        assert_eq!(target_v2.state_machine_version(), SHARD_SM_VERSION_V2);
        assert!(target_v2.shard_log().manifest_owned(1, &[0xF2; 32]));

        let mut target_v1 =
            ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V1, SHARD_SM_VERSION_V1);
        let err = target_v1
            .restore_snapshot(&legacy_v2_snap)
            .expect_err("v1 replica must reject snapshot with manifest_owners");
        assert!(
            err.contains("unsupported shard state machine version"),
            "{err}"
        );
    }

    /// The log of a group that began at V1 and recorded its move to V2 gives the same state
    /// when a replica that starts at V2 applies it.
    #[test]
    fn a_log_that_recorded_its_move_to_v2_replays_to_the_same_state_from_v2() {
        let job = JobId::new(7, 1);
        let moved = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: job,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 2000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let entries = [
            ShardCommand::CreateBatch {
                now_unix_ms: 1000,
                requests: vec![make_req(7, 1)],
            },
            ShardCommand::Placement(PlacementRecord::assigned(
                job,
                10,
                Attempt(1),
                PlacementEpoch(1),
                1,
                2,
                1_000,
            )),
            ShardCommand::SetStateMachineVersion {
                version: SHARD_SM_VERSION_V2,
            },
            ShardCommand::ManifestOwner {
                job_id: job,
                manifest: [0xE1; 32],
                capture_incarnation: 1,
            },
            ShardCommand::Exit {
                record: moved,
                result: None,
            },
        ];
        let replay = |initial| {
            let mut sm = ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V2, initial);
            for (index, entry) in (1u64..).zip(&entries) {
                sm.apply(index, LeaderTerm(1), &entry.encode().unwrap());
            }
            assert_eq!(sm.state_machine_version(), SHARD_SM_VERSION_V2);
            assert_eq!(sm.shard_log().job(job).unwrap().last_exit, Some(moved));
            assert!(sm.shard_log().manifest_owned(1, &[0xE1; 32]));
            sm.encode_snapshot().unwrap()
        };
        assert_eq!(replay(SHARD_SM_VERSION_V1), replay(SHARD_SM_VERSION_V2));
    }

    #[test]
    fn apply_set_sm_version_rejects_versions_above_supported_version() {
        // V1 replica receiving SetStateMachineVersion(V2) refuses without mutating version.
        let mut v1_sm =
            ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V1, SHARD_SM_VERSION_V1);
        let set_v2 = ShardCommand::SetStateMachineVersion {
            version: SHARD_SM_VERSION_V2,
        }
        .encode()
        .unwrap();
        let err = check_ok_reply(&v1_sm.apply(1, LeaderTerm(1), &set_v2))
            .expect_err("v1 replica must reject SetStateMachineVersion(V2)");
        assert!(
            matches!(err, RaftError::StateMachine(ref m) if m.contains("unknown shard command tag")),
            "unexpected error: {err:?}"
        );
        assert_eq!(v1_sm.state_machine_version(), SHARD_SM_VERSION_V1);

        // V2 replica receiving SetStateMachineVersion(V3) refuses without mutating version.
        let mut v2_sm =
            ShardStateMachine::with_versions(7, SHARD_SM_VERSION_V2, SHARD_SM_VERSION_V1);
        let set_v3 = ShardCommand::SetStateMachineVersion { version: 3 }
            .encode()
            .unwrap();
        let err = check_ok_reply(&v2_sm.apply(1, LeaderTerm(1), &set_v3))
            .expect_err("v2 replica must reject SetStateMachineVersion(3)");
        assert!(
            matches!(err, RaftError::StateMachine(ref m) if m.contains("unsupported shard state machine version")),
            "unexpected error: {err:?}"
        );
        assert_eq!(v2_sm.state_machine_version(), SHARD_SM_VERSION_V1);
    }

    #[test]
    fn apply_exit_with_result_stale_duplicate_encoding_bounds_and_snapshot_restore() {
        let tag = rvisor_protocol::BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        );
        let r_stale = BlobId::new(tag, [0x90; 32]);
        let r1 = BlobId::new(tag, [0x91; 32]);
        let r2 = BlobId::new(tag, [0x92; 32]);

        let mut build_req = make_req(7, 1);
        build_req.kind = rvisor_protocol::JobKind::ImageBuild;
        let create_cmd = ShardCommand::CreateBatch {
            now_unix_ms: 1_000,
            requests: vec![build_req],
        }
        .encode()
        .unwrap();

        let mut sm = ShardStateMachine::new(7);
        sm.apply(1, LeaderTerm(1), &create_cmd);
        let job_id = JobId::new(7, 1);

        let place_cmd = ShardCommand::Placement(PlacementRecord::assigned(
            job_id,
            10,
            Attempt(2),
            PlacementEpoch(2),
            1,
            100,
            1_000,
        ))
        .encode()
        .unwrap();
        check_ok_reply(&sm.apply(2, LeaderTerm(1), &place_cmd)).unwrap();

        let exit_rec = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: 10,
            epoch: PlacementEpoch(2),
            attempt: Attempt(2),
            exit_code: 0,
            reason: ExitReason::Exited,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };

        // Strict Raft CMD_EXIT wire lengths: 1 + 64 + 1 for None, 1 + 64 + 1 + 33 for Some.
        let none_cmd = ShardCommand::Exit {
            record: exit_rec,
            result: None,
        }
        .encode()
        .unwrap();
        assert_eq!(none_cmd.len(), 1 + ExitRecord::WIRE_LEN + 1);
        let some_cmd = ShardCommand::Exit {
            record: exit_rec,
            result: Some(r1),
        }
        .encode()
        .unwrap();
        assert_eq!(
            some_cmd.len(),
            1 + ExitRecord::WIRE_LEN + 1 + BlobId::WIRE_LEN
        );

        // Truncated, over-long, and invalid-presence CMD_EXIT payloads are refused.
        assert!(
            decode_exit_reply(&sm.apply(3, LeaderTerm(1), &none_cmd[..none_cmd.len() - 1]))
                .is_err()
        );
        let mut overlong_none = none_cmd.clone();
        overlong_none.push(0);
        assert!(decode_exit_reply(&sm.apply(4, LeaderTerm(1), &overlong_none)).is_err());
        let mut bad_presence = none_cmd.clone();
        *bad_presence.last_mut().unwrap() = 2;
        assert!(decode_exit_reply(&sm.apply(5, LeaderTerm(1), &bad_presence)).is_err());
        assert!(
            decode_exit_reply(&sm.apply(
                6,
                LeaderTerm(1),
                &some_cmd[..1 + ExitRecord::WIRE_LEN + 1]
            ))
            .is_err()
        );
        assert!(
            decode_exit_reply(&sm.apply(7, LeaderTerm(1), &some_cmd[..some_cmd.len() - 1]))
                .is_err()
        );
        let mut overlong_some = some_cmd.clone();
        overlong_some.push(0);
        assert!(decode_exit_reply(&sm.apply(8, LeaderTerm(1), &overlong_some)).is_err());
        assert_eq!(sm.log.job(job_id).unwrap().result, None);

        // Stale exit carrying a result is rejected and leaves no result.
        let stale_cmd = ShardCommand::Exit {
            record: ExitRecord {
                worker_id: 9,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                ..exit_rec
            },
            result: Some(r_stale),
        }
        .encode()
        .unwrap();
        assert!(decode_exit_reply(&sm.apply(9, LeaderTerm(1), &stale_cmd)).is_err());
        assert_eq!(sm.log.job(job_id).unwrap().result, None);

        // Current placement exit records r1; duplicate exit with r2 keeps r1.
        assert!(matches!(
            decode_exit_reply(&sm.apply(10, LeaderTerm(1), &some_cmd)).unwrap(),
            ExitOutcome::Recorded { .. }
        ));
        assert_eq!(sm.log.job(job_id).unwrap().result, Some(r1));

        let dup_cmd = ShardCommand::Exit {
            record: exit_rec,
            result: Some(r2),
        }
        .encode()
        .unwrap();
        assert!(matches!(
            decode_exit_reply(&sm.apply(11, LeaderTerm(1), &dup_cmd)).unwrap(),
            ExitOutcome::Deduplicated { .. }
        ));
        assert_eq!(sm.log.job(job_id).unwrap().result, Some(r1));

        let snap = sm.encode_snapshot().unwrap();
        let mut restored = ShardStateMachine::new(7);
        restored.restore_snapshot(&snap).unwrap();
        assert_eq!(restored.log.job(job_id).unwrap().result, Some(r1));
    }

    #[test]
    fn shard_sm_snapshot_rejects_v1_and_round_trips_full_v2_create_fields() {
        use rvisor_protocol::MESH_ID_BIT;

        let mut req = make_req(7, 1);
        req.environment_id = 55;
        req.mesh_ids = [
            MESH_ID_BIT | 0x10,
            MESH_ID_BIT | 0x20,
            MESH_ID_BIT | 0x30,
            MESH_ID_BIT | 0x40,
        ];
        req.attribution_id = [0x9E; 16];

        let mut sm = ShardStateMachine::new(7);
        let cmd = ShardCommand::CreateBatch {
            now_unix_ms: 1_000,
            requests: vec![req],
        }
        .encode()
        .unwrap();
        let reply = sm.apply(1, LeaderTerm(1), &cmd);
        let out = decode_create_batch_reply(1, LeaderTerm(1), &reply).unwrap();
        assert_eq!(out.created_count, 1);

        let snap = sm.encode_snapshot().unwrap();
        assert_eq!(
            u16::from_le_bytes(snap[4..6].try_into().unwrap()),
            SHARD_SM_SNAP_VERSION
        );
        assert_eq!(SHARD_SM_SNAP_VERSION, 2);

        let mut old_snap = snap.clone();
        old_snap[4..6].copy_from_slice(&1u16.to_le_bytes());
        let mut target = ShardStateMachine::new(7);
        let err = target
            .restore_snapshot(&old_snap)
            .expect_err("v1 RVSM snapshot must be refused");
        assert!(
            err.contains("unsupported shard state machine snapshot version: 1"),
            "unexpected error: {err}"
        );

        let mut restored = ShardStateMachine::new(7);
        restored.restore_snapshot(&snap).unwrap();
        assert_eq!(
            restored
                .shard_log()
                .job(JobId::new(7, 1))
                .unwrap()
                .create_request,
            req
        );
    }
}
