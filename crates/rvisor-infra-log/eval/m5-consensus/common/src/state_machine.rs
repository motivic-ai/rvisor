#![forbid(unsafe_code)]

//! Shared M5 shard request-log state machine.
//!
//! Decodes packed fixed-size 256-byte `rvisor_protocol::JobCreateRequest`
//! batches, enforces `RequestId -> JobId` idempotency until each request's
//! deadline (surviving log compaction / snapshots), and assigns strictly
//! monotonic shard-local `JobId { shard, sequence }` independent of
//! consensus log index.

use std::collections::{HashMap, VecDeque};

use rvisor_protocol::{
    CreateMode, JobCreateRequest, JobId, LeaderTerm, RequestId, ShardId, WireError,
};

/// Outcome for a single 256-byte `JobCreateRequest` inside a committed batch.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ItemOutcome {
    /// Freshly assigned `JobId`.
    Created(JobId),
    /// Duplicate retry before deadline; returned the original `JobId`.
    Deduped(JobId),
    /// Refused because `now_unix_ms > deadline_unix_ms`.
    Expired,
    /// Resume accepted for an existing `JobId`.
    Resumed(JobId),
}

/// Result returned to the leader's proposal caller once a batch commits and applies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchApplyOutcome {
    pub log_index: u64,
    pub leader_term: LeaderTerm,
    pub items: Vec<ItemOutcome>,
    pub created_count: u32,
    pub deduped_count: u32,
    pub expired_count: u32,
}

/// Deterministic shard state machine shared by all benchmark arms.
#[derive(Clone, Debug)]
pub struct ShardStateMachine {
    pub shard_id: ShardId,
    pub next_sequence: u64,
    pub last_applied_index: u64,
    pub last_applied_term: LeaderTerm,
    /// Idempotency map retained across compaction until `deadline_unix_ms`.
    pub request_dedup: HashMap<RequestId, (JobId, u64)>,
    pub total_created: u64,
    pub total_deduped: u64,
    pub total_expired: u64,
    /// FIFO deadline queue for O(1)-amortized incremental expiration without stop-the-world scans.
    expiry_queue: VecDeque<(u64, RequestId)>,
}

impl ShardStateMachine {
    pub fn new(shard_id: ShardId) -> Self {
        Self {
            shard_id,
            next_sequence: 1,
            last_applied_index: 0,
            last_applied_term: LeaderTerm(0),
            request_dedup: HashMap::new(),
            total_created: 0,
            total_deduped: 0,
            total_expired: 0,
            expiry_queue: VecDeque::new(),
        }
    }

    /// Apply a committed batch of packed 256-byte `JobCreateRequest` records.
    ///
    /// If `track_dedup` is `true`, retains `RequestId -> (JobId, deadline)` in
    /// `request_dedup` (required for retry/failover correctness). During multi-million
    /// steady-state throughput sweeps, callers may still enable `track_dedup = true`
    /// and periodically call `compact_expired` to bound memory, or pass `retain_limit`
    /// via `apply_create_batch_bounded` to simulate realistic deadline-window compaction.
    pub fn apply_create_batch(
        &mut self,
        log_index: u64,
        leader_term: LeaderTerm,
        payload: &[u8],
        now_unix_ms: u64,
        collect_items: bool,
    ) -> Result<BatchApplyOutcome, WireError> {
        if !payload.len().is_multiple_of(JobCreateRequest::WIRE_LEN) {
            return Err(WireError::TrailingBytes(
                payload.len() % JobCreateRequest::WIRE_LEN,
            ));
        }
        // Idempotent guard against duplicate log index replay.
        if log_index <= self.last_applied_index {
            return Ok(BatchApplyOutcome {
                log_index,
                leader_term,
                items: Vec::new(),
                created_count: 0,
                deduped_count: 0,
                expired_count: 0,
            });
        }

        let count = payload.len() / JobCreateRequest::WIRE_LEN;
        let mut items = if collect_items {
            Vec::with_capacity(count)
        } else {
            Vec::new()
        };
        let mut created_count = 0u32;
        let mut deduped_count = 0u32;
        let mut expired_count = 0u32;

        let (chunks, _) = payload.as_chunks::<{ JobCreateRequest::WIRE_LEN }>();
        for chunk in chunks {
            let req = JobCreateRequest::decode(chunk)?;
            let outcome = match req.flags.mode() {
                CreateMode::Create => {
                    if let Some(&(existing_id, deadline)) = self.request_dedup.get(&req.request_id)
                    {
                        if now_unix_ms > deadline {
                            expired_count += 1;
                            self.total_expired += 1;
                            ItemOutcome::Expired
                        } else {
                            deduped_count += 1;
                            self.total_deduped += 1;
                            ItemOutcome::Deduped(existing_id)
                        }
                    } else if now_unix_ms > req.deadline_unix_ms {
                        expired_count += 1;
                        self.total_expired += 1;
                        ItemOutcome::Expired
                    } else {
                        let id = JobId::new(self.shard_id, self.next_sequence);
                        self.next_sequence += 1;
                        self.request_dedup
                            .insert(req.request_id, (id, req.deadline_unix_ms));
                        self.expiry_queue
                            .push_back((req.deadline_unix_ms, req.request_id));
                        created_count += 1;
                        self.total_created += 1;
                        ItemOutcome::Created(id)
                    }
                }
                CreateMode::Resume => ItemOutcome::Resumed(req.job_id),
            };
            if collect_items {
                items.push(outcome);
            }
        }

        self.last_applied_index = log_index;
        self.last_applied_term = leader_term;

        // Incremental O(1)-amortized eviction of expired RequestId entries (bounded per batch
        // so sustained runs never incur a stop-the-world HashMap scan).
        let mut budget = count.saturating_mul(2).max(64);
        while budget > 0 {
            let Some(&(dl, req_id)) = self.expiry_queue.front() else {
                break;
            };
            if dl >= now_unix_ms {
                break;
            }
            self.expiry_queue.pop_front();
            if let Some(&(_, stored_dl)) = self.request_dedup.get(&req_id)
                && stored_dl < now_unix_ms
            {
                self.request_dedup.remove(&req_id);
            }
            budget -= 1;
        }

        Ok(BatchApplyOutcome {
            log_index,
            leader_term,
            items,
            created_count,
            deduped_count,
            expired_count,
        })
    }

    /// Evict expired `RequestId` entries whose deadline has passed, preserving all
    /// unexpired entries so retries remain idempotent across compaction.
    pub fn compact_expired(&mut self, now_unix_ms: u64) -> usize {
        let before = self.request_dedup.len();
        self.request_dedup
            .retain(|_, &mut (_, deadline)| deadline >= now_unix_ms);
        before - self.request_dedup.len()
    }

    /// Serialize full state machine (including unexpired `RequestId -> JobId` map)
    /// for Raft snapshots / learner catch-up.
    pub fn encode_snapshot(&self) -> Vec<u8> {
        let entry_count = self.request_dedup.len();
        let mut out = Vec::with_capacity(64 + entry_count * 34);
        out.extend_from_slice(&self.shard_id.to_le_bytes());
        out.extend_from_slice(&[0u8; 6]);
        out.extend_from_slice(&self.next_sequence.to_le_bytes());
        out.extend_from_slice(&self.last_applied_index.to_le_bytes());
        out.extend_from_slice(&self.last_applied_term.0.to_le_bytes());
        out.extend_from_slice(&self.total_created.to_le_bytes());
        out.extend_from_slice(&self.total_deduped.to_le_bytes());
        out.extend_from_slice(&self.total_expired.to_le_bytes());
        out.extend_from_slice(&(entry_count as u64).to_le_bytes());
        for (req_id, &(sb_id, deadline)) in &self.request_dedup {
            out.extend_from_slice(req_id);
            out.extend_from_slice(&sb_id.to_le_bytes());
            out.extend_from_slice(&deadline.to_le_bytes());
        }
        out
    }

    /// Restore full state machine from a binary snapshot.
    pub fn decode_snapshot(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 64 {
            return Err("snapshot too short".into());
        }
        let shard_id = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        let next_sequence = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let last_applied_index = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let last_applied_term = LeaderTerm(u64::from_le_bytes(bytes[24..32].try_into().unwrap()));
        let total_created = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
        let total_deduped = u64::from_le_bytes(bytes[40..48].try_into().unwrap());
        let total_expired = u64::from_le_bytes(bytes[48..56].try_into().unwrap());
        let entry_count = u64::from_le_bytes(bytes[56..64].try_into().unwrap()) as usize;

        let expected_len = 64 + entry_count * 34;
        if bytes.len() != expected_len {
            return Err(format!(
                "snapshot length mismatch: expected {expected_len}, got {}",
                bytes.len()
            ));
        }

        let mut request_dedup = HashMap::with_capacity(entry_count);
        let mut expiry_queue = VecDeque::with_capacity(entry_count);
        let mut pos = 64;
        for _ in 0..entry_count {
            let req_id: RequestId = bytes[pos..pos + 16].try_into().unwrap();
            let sb_id = JobId::from_le_bytes(bytes[pos + 16..pos + 26].try_into().unwrap());
            let deadline = u64::from_le_bytes(bytes[pos + 26..pos + 34].try_into().unwrap());
            request_dedup.insert(req_id, (sb_id, deadline));
            expiry_queue.push_back((deadline, req_id));
            pos += 34;
        }

        Ok(Self {
            shard_id,
            next_sequence,
            last_applied_index,
            last_applied_term,
            request_dedup,
            total_created,
            total_deduped,
            total_expired,
            expiry_queue,
        })
    }
}
