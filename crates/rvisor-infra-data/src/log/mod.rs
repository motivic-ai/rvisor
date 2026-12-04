//! Replicated log abstraction ([`DataLog`]) and group-commit CRC32C WAL ([`LocalWalDataLog`]).
//!
//! Mirrors `rvisor-infra-log::raft::ReplicatedLog` so `rvisor-infra-data` can bind directly onto
//! Raft once integrated while delivering high-throughput local durability today via
//! leader/follower group commit: one `fdatasync` covers every writer queued behind it.

mod codec;
mod group_commit;
#[cfg(test)]
mod tests;
mod wal;

use std::time::Duration;

use rvisor_protocol::LeaderTerm;

pub use wal::LocalWalDataLog;

use crate::error::DataError;

/// Binary magic bytes at the start of a local data WAL file (`"RVDW"`).
pub const DATA_WAL_MAGIC: [u8; 4] = *b"RVDW";

/// Current binary WAL file format version. v3 accompanies the v2 queue put layout with per-message
/// expiry (`WAL_CMD_QUEUE_PUT_V2`) and expiry drop records (`WAL_CMD_QUEUE_EXPIRE_SEQS`); older
/// WAL files are rejected cleanly on open.
pub const DATA_WAL_VERSION: u16 = 3;

const WAL_FILE_HEADER_LEN: usize = 12;
const WAL_RECORD_HEADER_LEN: usize = 25;
/// Maximum WAL record payload length (every WAL entry fits inside one `MAX_DATA_FRAME_LEN` frame).
pub const MAX_WAL_RECORD_PAYLOAD: usize = (crate::proto::MAX_DATA_FRAME_LEN as usize) - 128;

const REC_KIND_ENTRY: u8 = 1;
const REC_KIND_TERM_ADVANCE: u8 = 2;
const REC_KIND_COMPACT_MARKER: u8 = 3;

/// Local WAL durability policy.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum DurabilityMode {
    /// Pure in-memory log (no disk I/O; useful for ephemeral runs and fast unit tests).
    InMemory,
    /// Append CRC32C-checksummed records to the WAL file in OS page cache without per-write sync.
    WalBuffered,
    /// Append CRC32C-checksummed records; concurrent durable writers share one `fdatasync`,
    /// run by whichever of them finds no sync in flight.
    #[default]
    WalFdatasyncGroupCommit,
}

/// Group-commit counters since the log was opened.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CommitStats {
    /// `write` + `fdatasync` rounds.
    pub syncs: u64,
    /// Sync tokens (enqueue calls) those rounds covered.
    pub records: u64,
    /// Writers they covered: back-to-back enqueues from one thread count once.
    pub writers: u64,
    /// Time spent in `write` + `fdatasync`.
    pub sync_ns: u64,
    /// Rounds that held their batch open waiting for more writers, and the time they waited.
    pub coalesces: u64,
    pub coalesce_ns: u64,
    /// Rounds that found records already queued when the previous sync completed, and the time
    /// from that completion until the next round took its batch (before any coalescing wait).
    pub gaps: u64,
    pub gap_ns: u64,
    /// Waiters woken by the sync that covered them, and the time from that sync's completion
    /// until each ran.
    pub wakes: u64,
    pub wake_ns: u64,
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// `write` + `fdatasync`, then any extra latency [`LocalWalDataLog::set_bench_sync_delay`] set.
/// Single committed entry in a [`DataLog`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataLogEntry {
    /// Strictly increasing 1-based log index.
    pub index: u64,
    /// Leader term under which this entry was appended.
    pub term: LeaderTerm,
    /// Opaque serialized state-machine command bytes.
    pub payload: Vec<u8>,
}

/// The outcome of a write that was answered `Timeout` while its log entry was still in flight.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum UnresolvedSync {
    /// Not committed and not given up: ask again.
    Pending,
    /// Committed, at this log index.
    Committed(u64),
    /// It will not be applied by this node: refused, or leadership went before it committed.
    Lost,
}

/// Failure from [`DataLog::append_batch_enqueue`].
///
/// When `written_prefix > 0`, the first `written_prefix` records of the batch may already be in
/// the log and could not be removed; their outcome is unknown (`DataError::Timeout`), while the
/// remaining records were never written and take `error`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchEnqueueError {
    pub written_prefix: usize,
    pub error: DataError,
}

impl BatchEnqueueError {
    pub fn all(error: DataError) -> Self {
        Self {
            written_prefix: 0,
            error,
        }
    }

    pub fn error_for_record(&self, record_idx: usize) -> DataError {
        if record_idx < self.written_prefix {
            match &self.error {
                DataError::Timeout(_) => self.error.clone(),
                other => DataError::Timeout(format!(
                    "WAL batch write failed and written prefix could not be removed, outcome unknown: {other}"
                )),
            }
        } else {
            self.error.clone()
        }
    }

    pub fn into_data_error(self) -> DataError {
        if self.written_prefix > 0 {
            match self.error {
                DataError::Timeout(_) => self.error,
                other => DataError::Timeout(format!(
                    "WAL batch write failed and written prefix could not be removed, outcome unknown: {other}"
                )),
            }
        } else {
            self.error
        }
    }
}

impl From<DataError> for BatchEnqueueError {
    fn from(error: DataError) -> Self {
        Self::all(error)
    }
}

/// Default object-gate wait budget, matching the Raft node's default proposal wait.
pub(crate) const DEFAULT_PROPOSAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Abstract append-only replicated log mirroring `rvisor-infra-log::raft::ReplicatedLog`.
pub trait DataLog: Send + Sync {
    /// Check whether this member's state machine can still serve requests.
    /// After open, direct ring responders also use this check on the connection thread.
    fn check_state(&self) -> Result<(), DataError> {
        Ok(())
    }

    /// Append a single serialized state-machine command and return its 1-based index.
    fn append(&self, payload: &[u8]) -> Result<u64, DataError>;

    /// Upper bound for an object gate waiting for outstanding writes.
    fn proposal_timeout(&self) -> Duration {
        DEFAULT_PROPOSAL_TIMEOUT
    }

    /// Order a read with the actor's delivery of proposal receipts.
    fn actor_read_index(&self) -> Result<u64, DataError> {
        if self.is_replicated() {
            return Err(DataError::Timeout(
                "log cannot order a read with a parked receipt".into(),
            ));
        }
        self.linearize_barrier()
    }

    /// Number of proposals refused before append by the replicated log.
    fn refusal_generation(&self) -> u64 {
        0
    }

    /// Append in the admitted term. Queue-backed replicated logs fence at the actor.
    fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
        if term != self.leader_term() {
            return Err(DataError::NotLeader {
                leader_addr: String::new(),
                msg: "admitted term has ended".into(),
            });
        }
        self.append(payload)
    }

    /// Enqueue a single serialized state-machine command into the WAL without blocking on disk
    /// sync yet, returning `(log_index, sync_token)` for [`Self::wait_synced`].
    /// A replicated enqueue returns zero for an index assigned later. Its opaque token
    /// yields the committed index through [`Self::wait_synced_index`]. A replicated log that
    /// commits inside the enqueue returns the index here with token 0.
    ///
    /// On error, only `DataError::Timeout` may have appended. Every other error
    /// guarantees this command was refused. A log that hands a command off must return a token
    /// and report an unknown outcome through it: a timeout without a token has nothing to poll,
    /// and a later write can move the applied index past the record (#1991), as with a
    /// synchronous append that timed out.
    ///
    /// Allows callers to coalesce concurrent durable writers onto a single group-commit `fdatasync`
    /// while preserving strict WAL ordering.
    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        let idx = self.append(payload)?;
        Ok((idx, 0))
    }

    /// Like [`Self::append_enqueue`], optionally fencing the term and refusal generation
    /// before the replicated log appends the proposal.
    fn append_enqueue_for_term(
        &self,
        payload: &[u8],
        _expected_term: Option<LeaderTerm>,
        _unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.append_enqueue(payload)
    }

    /// Enqueue a single serialized state-machine command formed by concatenating `prefix` and
    /// `payload`, avoiding an intermediate heap copy on disk-backed WAL logs.
    fn append_enqueue_prefixed(
        &self,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<(u64, u64), DataError> {
        let mut combined = Vec::with_capacity(prefix.len() + payload.len());
        combined.extend_from_slice(prefix);
        combined.extend_from_slice(payload);
        self.append_enqueue(&combined)
    }

    /// Like [`Self::append_enqueue_prefixed`], with the same optional term and refusal
    /// generation fences as [`Self::append_enqueue_for_term`].
    fn append_enqueue_prefixed_for_term(
        &self,
        prefix: &[u8],
        payload: &[u8],
        _expected_term: Option<LeaderTerm>,
        _unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.append_enqueue_prefixed(prefix, payload)
    }

    /// Enqueue a batch of serialized state-machine commands into the WAL without blocking on disk
    /// sync yet, returning `(log_indices, sync_token)` for [`Self::wait_synced`]. Replicated
    /// enqueues return zero for each index until the batch commits.
    ///
    /// On error, `BatchEnqueueError::written_prefix` is the number of leading records that may
    /// already be in the log and could not be undone (their outcome is unknown).
    fn append_batch_enqueue(
        &self,
        payloads: &[Vec<u8>],
    ) -> Result<(Vec<u64>, u64), BatchEnqueueError> {
        let mut indices = Vec::with_capacity(payloads.len());
        let mut max_tok = 0u64;
        for (pos, payload) in payloads.iter().enumerate() {
            match self.append_enqueue(payload) {
                Ok((idx, tok)) => {
                    indices.push(idx);
                    max_tok = max_tok.max(tok);
                }
                Err(error) => {
                    return Err(BatchEnqueueError {
                        written_prefix: pos,
                        error,
                    });
                }
            }
        }
        Ok((indices, max_tok))
    }

    /// Like [`Self::append_batch_enqueue`], with the same optional term and refusal
    /// generation fences as [`Self::append_enqueue_for_term`].
    fn append_batch_enqueue_for_term(
        &self,
        payloads: &[Vec<u8>],
        _expected_term: Option<LeaderTerm>,
        _unless_refused_since: Option<u64>,
    ) -> Result<(Vec<u64>, u64), BatchEnqueueError> {
        self.append_batch_enqueue(payloads)
    }

    /// Block until the `sync_token` returned by [`Self::append_enqueue`] is durably persisted.
    fn wait_synced(&self, _sync_token: u64) -> Result<(), DataError> {
        Ok(())
    }

    /// Like [`Self::wait_synced`], also returning the committed log index when known (used by
    /// replicated logs whose index is assigned asynchronously by the consensus actor).
    fn wait_synced_index(&self, sync_token: u64) -> Result<u64, DataError> {
        self.wait_synced(sync_token)?;
        Ok(0)
    }

    /// Whether `sync_token` is a write whose wait ran out (`wait_synced*` answered `Timeout`)
    /// while the log still tracks it, so that [`Self::poll_unresolved`] will say what became of
    /// it. `false` for a log whose `Timeout` is final.
    fn is_unresolved(&self, _sync_token: u64) -> bool {
        false
    }

    /// What became of a write for which [`Self::is_unresolved`] was true. A resolved outcome is
    /// reported once; after it the token is forgotten.
    fn poll_unresolved(&self, _sync_token: u64) -> UnresolvedSync {
        UnresolvedSync::Lost
    }

    /// Stop tracking an unresolved write whose outcome nobody will ask for.
    fn forget_unresolved(&self, _sync_token: u64) {}

    /// Return the highest `sync_token` known to be durably persisted on disk if this log
    /// guarantees monotonic `sync_token` durability (all tokens `<= returned` are durable).
    /// Returns `None` for custom or replicated logs without monotonic local sync tokens.
    fn synced_token(&self) -> Option<u64> {
        None
    }

    /// Append a batch of commands atomically and return their assigned 1-based indices.
    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError>;

    /// Return all retained entries with `entry.index >= from_index` in ascending index order.
    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError>;

    /// Return the current consensus leader term.
    fn leader_term(&self) -> LeaderTerm;

    /// Advance the leader term monotonically (no-op if `term <= current`).
    fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError>;

    /// Return the highest log index ever appended (`0` if empty).
    fn last_index(&self) -> u64;

    /// Discard retained log entries with `index <= up_to_index` while preserving `last_index`
    /// and `leader_term`.
    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError>;

    /// Flush and sync any pending WAL writes.
    fn flush(&self) -> Result<(), DataError>;

    /// Returns `true` when this log replicates entries across a consensus group (e.g. Raft),
    /// instructing [`crate::DataService`] to inline spilled blob payloads in log entries so
    /// replicas with independent local blob stores stay self-contained.
    fn is_replicated(&self) -> bool {
        false
    }

    /// Returns `true` if this replica is currently the consensus leader (always `true` for
    /// single-node local WAL logs).
    fn is_leader(&self) -> bool {
        true
    }

    /// Verify leadership before executing a mutating operation; returns
    /// [`DataError::NotLeader`] on non-leader Raft replicas.
    fn check_leader(&self) -> Result<(), DataError> {
        Ok(())
    }

    /// Execute a linearizable consensus read barrier (e.g., Raft `ReadIndex`) before serving
    /// authoritative state after leadership takeover. Returns the barrier commit index.
    fn linearize_barrier(&self) -> Result<u64, DataError> {
        Ok(self.last_index())
    }

    /// Like [`Self::linearize_barrier`], but bypasses any local leader lease and waits for any
    /// timed-out synchronous proposals from the current term to resolve before confirming quorum.
    fn quorum_barrier(&self) -> Result<u64, DataError> {
        self.linearize_barrier()
    }

    /// Return a serialized state-machine snapshot `(applied_index, snapshot_bytes)` if this log
    /// maintains a compacted checkpoint (such as [`crate::RaftDataLog`] backed by
    /// [`crate::DataRaftStateMachine`]).
    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        Ok(None)
    }

    /// Whether [`Self::state_snapshot`] returns one, without building it. A service on such a
    /// log replaces every catalog entry when it takes leadership; on any other log the entries
    /// stay across terms.
    fn has_state_snapshot(&self) -> bool {
        false
    }

    /// Return `(applied_index, snapshot_index, applied_bytes)` for replicated logs that support
    /// automatic background compaction, or `None` when automatic compaction does not apply
    /// (such as single-node [`LocalWalDataLog`]).
    fn compaction_status(&self) -> Option<(u64, u64, u64)> {
        None
    }

    /// Return a fast estimate of the serialized state-machine snapshot byte size, if available,
    /// so automatic Raft compaction can skip `compact_up_to` without running synchronous snapshot
    /// serialization when live state exceeds `MAX_SNAPSHOT_BYTES`.
    fn estimated_snapshot_bytes(&self) -> Option<u64> {
        None
    }
}
