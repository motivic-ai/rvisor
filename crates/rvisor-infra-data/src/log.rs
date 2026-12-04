//! Replicated log abstraction ([`DataLog`]) and group-commit CRC32C WAL ([`LocalWalDataLog`]).
//!
//! Mirrors `rvisor-infra-log::raft::ReplicatedLog` so `rvisor-infra-data` can bind directly onto
//! Raft once integrated while delivering high-throughput local durability today via
//! leader/follower group commit: one `fdatasync` covers every writer queued behind it.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, ErrorKind, IoSlice, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use rvisor_protocol::LeaderTerm;

use crate::error::DataError;
use crate::util::crc32c_update;

/// Maximum buffered byte volume in `GroupCommitQueue` before flushing immediately even during an
/// adaptive coalesce window.
const COALESCE_FLUSH_BYTES: usize = 256 * 1024;
const INITIAL_SETTLE_WAIT: Duration = Duration::from_micros(220);
const IDLE_GAP_WAIT: Duration = Duration::from_micros(120);
const HARD_COALESCE_CAP: Duration = Duration::from_micros(450);
const STACK_WAL_WRITE_SMALL: usize = 512;
const STACK_WAL_WRITE_MAX: usize = 4096;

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

fn record_crc(kind: u8, index: u64, term: u64, payload: &[u8]) -> u32 {
    let mut header = [0u8; 21];
    header[0] = kind;
    header[1..9].copy_from_slice(&index.to_le_bytes());
    header[9..17].copy_from_slice(&term.to_le_bytes());
    header[17..21].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    let crc = crc32c_update(0, &header);
    crc32c_update(crc, payload)
}

fn encode_wal_file_header() -> [u8; WAL_FILE_HEADER_LEN] {
    let mut out = [0u8; WAL_FILE_HEADER_LEN];
    out[0..4].copy_from_slice(&DATA_WAL_MAGIC);
    out[4..6].copy_from_slice(&DATA_WAL_VERSION.to_le_bytes());
    out
}

#[inline]
fn encode_record_header(
    kind: u8,
    index: u64,
    term: u64,
    payload: &[u8],
) -> [u8; WAL_RECORD_HEADER_LEN] {
    encode_record_header_parts(kind, index, term, &[], payload)
}

#[inline]
fn encode_record_header_parts(
    kind: u8,
    index: u64,
    term: u64,
    prefix: &[u8],
    payload: &[u8],
) -> [u8; WAL_RECORD_HEADER_LEN] {
    let mut hdr = [0u8; WAL_RECORD_HEADER_LEN];
    hdr[0] = kind;
    hdr[1..9].copy_from_slice(&index.to_le_bytes());
    hdr[9..17].copy_from_slice(&term.to_le_bytes());
    let total_len = prefix.len() + payload.len();
    hdr[17..21].copy_from_slice(&(total_len as u32).to_le_bytes());
    let mut crc = crc32c_update(0, &hdr[..21]);
    if !prefix.is_empty() {
        crc = crc32c_update(crc, prefix);
    }
    crc = crc32c_update(crc, payload);
    hdr[21..25].copy_from_slice(&crc.to_le_bytes());
    hdr
}

fn encode_record_into(
    out: &mut Vec<u8>,
    kind: u8,
    index: u64,
    term: u64,
    payload: &[u8],
) -> Result<(), DataError> {
    if payload.len() > MAX_WAL_RECORD_PAYLOAD {
        return Err(DataError::InvalidArgument(format!(
            "WAL record payload {} exceeds max {MAX_WAL_RECORD_PAYLOAD}",
            payload.len()
        )));
    }
    let hdr = encode_record_header(kind, index, term, payload);
    out.reserve(WAL_RECORD_HEADER_LEN + payload.len());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(payload);
    Ok(())
}

/// Write a 25-byte record header and payload slice using `writev` (zero heap allocation, zero
/// payload memcpy), handling partial writes and `EINTR` safely.
fn write_all_vectored_pair(file: &mut File, hdr: &[u8], payload: &[u8]) -> std::io::Result<()> {
    let mut h_off = 0usize;
    let mut p_off = 0usize;
    while h_off < hdr.len() || p_off < payload.len() {
        let written = if h_off < hdr.len() && p_off < payload.len() {
            let bufs = [IoSlice::new(&hdr[h_off..]), IoSlice::new(&payload[p_off..])];
            file.write_vectored(&bufs)
        } else if h_off < hdr.len() {
            file.write(&hdr[h_off..])
        } else {
            file.write(&payload[p_off..])
        };
        match written {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write WAL record bytes",
                ));
            }
            Ok(n) => {
                let h_rem = hdr.len() - h_off;
                if n <= h_rem {
                    h_off += n;
                } else {
                    h_off = hdr.len();
                    p_off += n - h_rem;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

struct WalState {
    term: LeaderTerm,
    last_index: u64,
    compacted_up_to: u64,
    /// Retained full entries ONLY for `DurabilityMode::InMemory`.
    entries: BTreeMap<u64, DataLogEntry>,
    /// File byte offsets for `REC_KIND_ENTRY` records (`index -> offset`) on disk-backed modes.
    /// Avoids cloning multi-megabyte payloads into RAM on every append!
    disk_offsets: BTreeMap<u64, u64>,
    /// Exact logical end offset of `data.wal` for disk-backed modes.
    disk_write_offset: u64,
    buffered_file: Option<File>,
    buffered_poisoned: Option<String>,
    #[cfg(test)]
    fail_buffered_write_after: Option<usize>,
    #[cfg(test)]
    fail_buffered_truncate: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn poisoned_err(err: &str) -> DataError {
    DataError::Io(format!(
        "WAL group-commit committer poisoned after I/O failure, not applied: {err}"
    ))
}

fn outcome_unknown_err(err: &str) -> DataError {
    DataError::Timeout(format!(
        "WAL write or fdatasync failed and the batch is still in the log, outcome unknown: {err}"
    ))
}

struct PendingWrites {
    bytes: Vec<u8>,
    /// Writers buffered in `bytes`. Back-to-back enqueues from one thread count once, so one
    /// connection's burst never reads as company worth waiting for.
    writers: u64,
    last_writer: Option<ThreadId>,
    /// Sync token of the newest enqueued record; bumped by every enqueue.
    next_seq: u64,
    /// Set once a write or sync fails; never cleared until reopen.
    poisoned: Option<String>,
    leader_waiting: bool,
}

struct SyncProgress {
    /// Highest token written and `fdatasync`ed.
    synced_seq: u64,
    /// A leader owns `LeaderIo` and is writing.
    leading: bool,
    /// Compaction is swapping the file; no leader may start.
    paused: bool,
    waiters: u32,
    poisoned: Option<String>,
    synced_at: Instant,
    wakes: u64,
    wake_ns: u64,
    /// Newest token of a failed batch that could not be cut off the file: a restart may
    /// replay every token up to it.
    unknown_seq: u64,
}

struct LeaderIo {
    file: File,
    /// File length after the last successful sync (`None` if it could not be read).
    synced_len: Option<u64>,
    buf: Vec<u8>,
    recent_writers: [u64; 2],
    disjoint_target: u64,
    /// Token covered by the previous round.
    led_seq: u64,
    /// When the previous round completed with records already queued.
    queued_since: Option<Instant>,
    stats: CommitStats,
}

/// Patient leader/follower group commit: the first waiter to find no sync in flight writes and
/// syncs everything pending on its own thread (holding a batch open up to `HARD_COALESCE_CAP`
/// when recent batches show concurrent writers); waiters arriving meanwhile queue and are synced
/// by the next leader. Zero background threads. Lock order: `io` before `pending`; `sync` is
/// never held with either.
struct GroupCommitHandle {
    pending: Mutex<PendingWrites>,
    pending_cv: Condvar,
    sync: Mutex<SyncProgress>,
    sync_cv: Condvar,
    io: Mutex<LeaderIo>,
    synced_seq_atomic: AtomicU64,
    extra_sync_ns: AtomicU64,
    #[cfg(test)]
    panic_in_lead: std::sync::atomic::AtomicBool,
    /// Syncs (batch or repair) still to fail on purpose.
    #[cfg(test)]
    fail_syncs: std::sync::atomic::AtomicU32,
}

fn file_len(file: &File) -> Option<u64> {
    file.metadata().ok().map(|m| m.len())
}

/// Cut a failed batch off the file so no restart can replay it. After a failed sync Linux
/// may have dropped the batch's pages or marked them clean, so nothing but the truncation,
/// synced on its own, is relied on.
fn remove_unsynced_file(file: &File, synced_len: Option<u64>) -> std::io::Result<()> {
    let len = synced_len.ok_or_else(|| std::io::Error::other("synced WAL length unknown"))?;
    file.set_len(len)?;
    file.sync_data()
}

#[cfg(test)]
fn injected_failure(fail_syncs: &std::sync::atomic::AtomicU32) -> std::io::Result<()> {
    match fail_syncs.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)) {
        Ok(_) => Err(std::io::Error::other("injected fdatasync failure")),
        Err(_) => Ok(()),
    }
}

impl GroupCommitHandle {
    fn new(file: File) -> Self {
        Self {
            pending: Mutex::new(PendingWrites {
                bytes: Vec::with_capacity(64 * 1024),
                writers: 0,
                last_writer: None,
                next_seq: 0,
                poisoned: None,
                leader_waiting: false,
            }),
            pending_cv: Condvar::new(),
            sync: Mutex::new(SyncProgress {
                synced_seq: 0,
                leading: false,
                paused: false,
                waiters: 0,
                poisoned: None,
                synced_at: Instant::now(),
                wakes: 0,
                wake_ns: 0,
                unknown_seq: 0,
            }),
            sync_cv: Condvar::new(),
            io: Mutex::new(LeaderIo {
                synced_len: file_len(&file),
                file,
                buf: Vec::with_capacity(64 * 1024),
                recent_writers: [1, 1],
                disjoint_target: 0,
                led_seq: 0,
                queued_since: None,
                stats: CommitStats::default(),
            }),
            synced_seq_atomic: AtomicU64::new(0),
            extra_sync_ns: AtomicU64::new(0),
            #[cfg(test)]
            panic_in_lead: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_syncs: std::sync::atomic::AtomicU32::new(0),
        }
    }

    fn push(&self, len: usize, encode: impl FnOnce(&mut Vec<u8>)) -> Result<u64, DataError> {
        let me = std::thread::current().id();
        let mut q = lock(&self.pending);
        if let Some(ref err) = q.poisoned {
            return Err(poisoned_err(err));
        }
        q.bytes.reserve(len);
        encode(&mut q.bytes);
        if q.last_writer != Some(me) {
            q.last_writer = Some(me);
            q.writers += 1;
        }
        q.next_seq += 1;
        let seq = q.next_seq;
        let wake = q.leader_waiting;
        drop(q);
        if wake {
            self.pending_cv.notify_one();
        }
        Ok(seq)
    }

    /// Enqueue raw `bytes` and return the token `wait_synced` must wait for.
    #[cfg(test)]
    fn enqueue(&self, bytes: &[u8]) -> Result<u64, DataError> {
        self.push(bytes.len(), |buf| buf.extend_from_slice(bytes))
    }

    fn enqueue_record(
        &self,
        kind: u8,
        index: u64,
        term: u64,
        payload: &[u8],
    ) -> Result<u64, DataError> {
        self.enqueue_record_parts(kind, index, term, &[], payload)
    }

    fn enqueue_record_parts(
        &self,
        kind: u8,
        index: u64,
        term: u64,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<u64, DataError> {
        let hdr = encode_record_header_parts(kind, index, term, prefix, payload);
        let len = WAL_RECORD_HEADER_LEN + prefix.len() + payload.len();
        self.push(len, |buf| {
            buf.extend_from_slice(&hdr);
            buf.extend_from_slice(prefix);
            buf.extend_from_slice(payload);
        })
    }

    /// Encode a contiguous batch of `REC_KIND_ENTRY` records under one lock acquisition.
    fn enqueue_records_batch(
        &self,
        first_index: u64,
        term: u64,
        payloads: &[Vec<u8>],
    ) -> Result<u64, DataError> {
        let headers: Vec<_> = payloads
            .iter()
            .zip(first_index..)
            .map(|(p, idx)| encode_record_header(REC_KIND_ENTRY, idx, term, p))
            .collect();
        let len = payloads
            .iter()
            .map(|p| WAL_RECORD_HEADER_LEN + p.len())
            .sum();
        self.push(len, |buf| {
            for (hdr, payload) in headers.iter().zip(payloads) {
                buf.extend_from_slice(hdr);
                buf.extend_from_slice(payload);
            }
        })
    }

    fn current_sync_seq(&self) -> Result<u64, DataError> {
        let q = lock(&self.pending);
        match q.poisoned {
            Some(ref err) => Err(poisoned_err(err)),
            None => Ok(q.next_seq),
        }
    }

    #[inline]
    fn synced_seq_fast(&self) -> u64 {
        self.synced_seq_atomic.load(Ordering::Acquire)
    }

    fn is_synced(&self, target_seq: u64) -> Result<bool, DataError> {
        let s = lock(&self.sync);
        if s.synced_seq >= target_seq {
            return Ok(true);
        }
        match s.poisoned {
            Some(ref err) => Err(if target_seq <= s.unknown_seq {
                outcome_unknown_err(err)
            } else {
                poisoned_err(err)
            }),
            None => Ok(false),
        }
    }

    /// Block until `target_seq` is durable, leading the sync when none is in flight.
    /// Once poisoned, a token synced before stays `Ok(())`; a later one fails with
    /// [`DataError::Timeout`] if a restart may replay it, else with [`DataError::Io`].
    fn wait_synced(&self, target_seq: u64) -> Result<(), DataError> {
        if self.synced_seq_fast() >= target_seq {
            return Ok(());
        }
        let mut s = lock(&self.sync);
        loop {
            if s.synced_seq >= target_seq {
                return Ok(());
            }
            if let Some(ref err) = s.poisoned {
                return Err(if target_seq <= s.unknown_seq {
                    outcome_unknown_err(err)
                } else {
                    poisoned_err(err)
                });
            }
            if s.leading || s.paused {
                s = self.wait_sync_cv(s, target_seq);
                continue;
            }
            s.leading = true;
            drop(s);
            let unwind = LeaderUnwind(self);
            let led_seq = self.lead();
            std::mem::forget(unwind);
            s = lock(&self.sync);
            if s.poisoned.is_none() && led_seq < target_seq {
                return Err(DataError::InternalError(format!(
                    "WAL sync token {target_seq} was never issued (latest {led_seq})"
                )));
            }
        }
    }

    fn wait_sync_cv<'a>(
        &self,
        mut s: MutexGuard<'a, SyncProgress>,
        target_seq: u64,
    ) -> MutexGuard<'a, SyncProgress> {
        s.waiters += 1;
        s = self.sync_cv.wait(s).unwrap_or_else(|e| e.into_inner());
        s.waiters -= 1;
        if s.synced_seq >= target_seq {
            s.wakes += 1;
            s.wake_ns += nanos(s.synced_at.elapsed());
        }
        s
    }

    /// Write and sync everything pending; the caller has set `sync.leading`. Returns the newest
    /// token the batch covered.
    fn lead(&self) -> u64 {
        let mut io_guard = lock(&self.io);
        let io = &mut *io_guard;
        if let Some(t) = io.queued_since.take() {
            io.stats.gaps += 1;
            io.stats.gap_ns += nanos(t.elapsed());
        }
        let target = io.recent_writers[0]
            .max(io.recent_writers[1])
            .max(std::mem::take(&mut io.disjoint_target));
        let (seq, writers, mut err) = {
            let mut q = lock(&self.pending);
            if target > 1 && q.writers < target && q.bytes.len() < COALESCE_FLUSH_BYTES {
                let t = Instant::now();
                q = self.coalesce(q, target);
                io.stats.coalesces += 1;
                io.stats.coalesce_ns += nanos(t.elapsed());
            }
            io.buf.clear();
            std::mem::swap(&mut io.buf, &mut q.bytes);
            q.last_writer = None;
            (
                q.next_seq,
                std::mem::take(&mut q.writers),
                q.poisoned.clone(),
            )
        };
        let mut unknown = false;
        if err.is_none() && !io.buf.is_empty() {
            #[cfg(test)]
            if self.panic_in_lead.swap(false, Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
                panic!("injected leader panic");
            }
            let started = Instant::now();
            let res = io.file.write_all(&io.buf).and_then(|()| {
                self.sync_data(&io.file)?;
                let extra = self.extra_sync_ns.load(Ordering::Relaxed);
                if extra > 0 {
                    std::thread::sleep(Duration::from_nanos(extra));
                }
                Ok(())
            });
            let elapsed = started.elapsed();
            io.stats.syncs += 1;
            io.stats.records += seq - io.led_seq;
            io.stats.writers += writers;
            io.stats.sync_ns += nanos(elapsed);
            io.led_seq = seq;
            match res {
                Ok(()) => {
                    if let Some(len) = &mut io.synced_len {
                        *len += io.buf.len() as u64;
                    }
                }
                Err(e) => {
                    err = Some(match self.remove_unsynced(io) {
                        Ok(()) => e.to_string(),
                        Err(repair) => {
                            unknown = true;
                            format!("{e} (cutting the batch off the log failed: {repair})")
                        }
                    });
                }
            }
        }
        io.recent_writers = [io.recent_writers[1], writers.max(1)];
        let arrived = {
            let mut q = lock(&self.pending);
            if let Some(ref msg) = err {
                q.poisoned.get_or_insert_with(|| msg.clone());
            }
            q.writers
        };
        if arrived > 0 {
            io.disjoint_target = writers.saturating_add(arrived);
            io.queued_since = Some(Instant::now());
        }
        drop(io_guard);
        let wake = {
            let mut s = lock(&self.sync);
            match err {
                None => {
                    if seq > s.synced_seq {
                        s.synced_seq = seq;
                        s.synced_at = Instant::now();
                        self.synced_seq_atomic.store(seq, Ordering::Release);
                    }
                }
                Some(msg) => {
                    s.poisoned.get_or_insert(msg);
                    if unknown {
                        s.unknown_seq = seq;
                    }
                }
            }
            s.leading = false;
            s.waiters > 0
        };
        if wake {
            self.sync_cv.notify_all();
        }
        seq
    }

    fn sync_data(&self, file: &File) -> std::io::Result<()> {
        #[cfg(test)]
        injected_failure(&self.fail_syncs)?;
        file.sync_data()
    }

    fn remove_unsynced(&self, io: &LeaderIo) -> std::io::Result<()> {
        #[cfg(test)]
        injected_failure(&self.fail_syncs)?;
        remove_unsynced_file(&io.file, io.synced_len)
    }

    /// Hold the batch open for bounded settle/idle windows (capped at `HARD_COALESCE_CAP`) while
    /// recent batches show more concurrent writers than are queued, so split waves share one
    /// `fdatasync`.
    fn coalesce<'a>(
        &self,
        mut q: MutexGuard<'a, PendingWrites>,
        target: u64,
    ) -> MutexGuard<'a, PendingWrites> {
        let now = Instant::now();
        let hard_deadline = now + HARD_COALESCE_CAP;
        let mut idle_deadline = now + INITIAL_SETTLE_WAIT;
        let mut seen = q.writers;
        q.leader_waiting = true;
        while q.writers < target && q.bytes.len() < COALESCE_FLUSH_BYTES && q.poisoned.is_none() {
            let cur = Instant::now();
            let deadline = hard_deadline.min(idle_deadline);
            if cur >= deadline {
                break;
            }
            let (next, res) = self
                .pending_cv
                .wait_timeout(q, deadline - cur)
                .unwrap_or_else(|e| e.into_inner());
            q = next;
            if q.writers > seen {
                seen = q.writers;
                idle_deadline = Instant::now() + IDLE_GAP_WAIT;
            } else if res.timed_out() {
                break;
            }
        }
        q.leader_waiting = false;
        q
    }

    /// Sync everything queued and stop new leaders while compaction swaps the file.
    /// Caller MUST hold `LocalWalDataLog::inner` so nothing is enqueued meanwhile.
    fn pause_and_drain(&self) -> Result<(), DataError> {
        let seq = self.current_sync_seq()?;
        self.wait_synced(seq)
            .map_err(|e| DataError::Io(format!("WAL drain failed: {e}")))?;
        let mut s = lock(&self.sync);
        while s.leading {
            s = self.wait_sync_cv(s, u64::MAX);
        }
        if let Some(ref err) = s.poisoned {
            return Err(DataError::Io(format!("WAL drain failed: {err}")));
        }
        s.paused = true;
        Ok(())
    }

    /// Permanently fail every pending and future sync, then release a paused committer.
    fn poison(&self, msg: String) {
        lock(&self.pending).poisoned = Some(msg.clone());
        lock(&self.sync).poisoned = Some(msg);
        self.resume(None);
    }

    /// Let leaders run again, optionally on a freshly compacted file.
    fn resume(&self, new_file: Option<File>) {
        if let Some(f) = new_file {
            let mut io = lock(&self.io);
            io.synced_len = file_len(&f);
            io.file = f;
        }
        lock(&self.sync).paused = false;
        self.sync_cv.notify_all();
    }

    fn stats(&self) -> CommitStats {
        let mut st = lock(&self.io).stats;
        let s = lock(&self.sync);
        st.wakes = s.wakes;
        st.wake_ns = s.wake_ns;
        st
    }
}

/// Armed around `lead()`: a leader that unwinds poisons the log and hands leadership back, so
/// waiters fail instead of hanging on `leading`.
struct LeaderUnwind<'a>(&'a GroupCommitHandle);

impl Drop for LeaderUnwind<'_> {
    fn drop(&mut self) {
        let gc = self.0;
        gc.poison("WAL group-commit leader panicked".to_string());
        lock(&gc.sync).leading = false;
        gc.sync_cv.notify_all();
    }
}

impl Drop for GroupCommitHandle {
    fn drop(&mut self) {
        let unsynced = !lock(&self.pending).bytes.is_empty();
        if unsynced && lock(&self.sync).poisoned.is_none() {
            self.lead();
        }
    }
}

/// Durable local CRC32C WAL implementing [`DataLog`] with in-memory, buffered, and group-commit
/// `fdatasync` modes.
pub struct LocalWalDataLog {
    #[cfg(test)]
    pub(crate) before_append: std::sync::OnceLock<Box<dyn Fn(u8) + Send + Sync>>,
    mode: DurabilityMode,
    state_dir: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    inner: Mutex<WalState>,
    group_commit: Option<GroupCommitHandle>,
}

impl std::fmt::Debug for LocalWalDataLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let retained = if self.mode == DurabilityMode::InMemory {
            guard.entries.len()
        } else {
            guard.disk_offsets.len()
        };
        f.debug_struct("LocalWalDataLog")
            .field("mode", &self.mode)
            .field("term", &guard.term)
            .field("last_index", &guard.last_index)
            .field("retained_entries", &retained)
            .finish()
    }
}

impl LocalWalDataLog {
    /// Create a pure in-memory [`LocalWalDataLog`].
    pub fn in_memory() -> Self {
        Self {
            #[cfg(test)]
            before_append: Default::default(),
            mode: DurabilityMode::InMemory,
            state_dir: None,
            wal_path: None,
            inner: Mutex::new(WalState {
                term: LeaderTerm(1),
                last_index: 0,
                compacted_up_to: 0,
                entries: BTreeMap::new(),
                disk_offsets: BTreeMap::new(),
                disk_write_offset: 0,
                buffered_file: None,
                buffered_poisoned: None,
                #[cfg(test)]
                fail_buffered_write_after: None,
                #[cfg(test)]
                fail_buffered_truncate: false,
            }),
            group_commit: None,
        }
    }

    /// Open or create a persistent WAL in `state_dir` using `mode`.
    ///
    /// Performs CRC32C validation and torn-tail truncation automatically on recovery.
    pub fn open(state_dir: impl AsRef<Path>, mode: DurabilityMode) -> Result<Self, DataError> {
        if mode == DurabilityMode::InMemory {
            return Ok(Self::in_memory());
        }
        let dir = state_dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let wal_path = dir.join("data.wal");

        let mut term = LeaderTerm(1);
        let mut last_index = 0u64;
        let mut compacted_up_to = 0u64;
        let mut disk_offsets = BTreeMap::new();

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&wal_path)?;

        let file_len = file.metadata()?.len();
        let disk_write_offset = if file_len == 0 {
            file.write_all(&encode_wal_file_header())?;
            file.sync_data()?;
            sync_parent_dir(&dir)?;
            WAL_FILE_HEADER_LEN as u64
        } else {
            let mut hdr = [0u8; WAL_FILE_HEADER_LEN];
            if file_len < WAL_FILE_HEADER_LEN as u64 {
                return Err(DataError::InternalError(format!(
                    "corrupt WAL header in {} (length {file_len})",
                    wal_path.display()
                )));
            }
            file.read_exact(&mut hdr)?;
            if hdr[0..4] != DATA_WAL_MAGIC {
                return Err(DataError::InternalError(format!(
                    "invalid WAL magic in {}",
                    wal_path.display()
                )));
            }
            let ver = u16::from_le_bytes([hdr[4], hdr[5]]);
            if ver != DATA_WAL_VERSION {
                return Err(DataError::InternalError(format!(
                    "unsupported WAL version {ver} in {}",
                    wal_path.display()
                )));
            }

            let mut valid_offset = WAL_FILE_HEADER_LEN as u64;
            let mut reader = BufReader::with_capacity(64 * 1024, &file);
            let mut rec_hdr = [0u8; WAL_RECORD_HEADER_LEN];
            let mut payload_buf = Vec::new();
            loop {
                match read_exact_or_eof(&mut reader, &mut rec_hdr)? {
                    ReadOutcome::Eof => break,
                    ReadOutcome::Truncated => {
                        // Torn tail at record header boundary; truncate back to last valid record.
                        break;
                    }
                    ReadOutcome::Full => {}
                }
                let kind = rec_hdr[0];
                let index = u64::from_le_bytes(rec_hdr[1..9].try_into().unwrap());
                let rec_term = u64::from_le_bytes(rec_hdr[9..17].try_into().unwrap());
                let payload_len = u32::from_le_bytes(rec_hdr[17..21].try_into().unwrap()) as usize;
                let expected_crc = u32::from_le_bytes(rec_hdr[21..25].try_into().unwrap());

                // Guard against oversized/corrupt payload_len BEFORE allocating!
                let remaining_bytes =
                    file_len.saturating_sub(valid_offset + WAL_RECORD_HEADER_LEN as u64);
                if payload_len > MAX_WAL_RECORD_PAYLOAD || (payload_len as u64) > remaining_bytes {
                    break;
                }
                payload_buf.resize(payload_len, 0);
                match read_exact_or_eof(&mut reader, &mut payload_buf)? {
                    ReadOutcome::Full => {}
                    ReadOutcome::Eof | ReadOutcome::Truncated => break,
                }
                let actual_crc = record_crc(kind, index, rec_term, &payload_buf);
                if actual_crc != expected_crc {
                    // Torn or corrupted tail record; truncate at last valid offset.
                    break;
                }

                let rec_start = valid_offset;
                valid_offset += (WAL_RECORD_HEADER_LEN + payload_len) as u64;
                if rec_term > term.0 {
                    term = LeaderTerm(rec_term);
                }
                match kind {
                    REC_KIND_ENTRY => {
                        if index > last_index {
                            last_index = index;
                        }
                        disk_offsets.insert(index, rec_start);
                    }
                    REC_KIND_TERM_ADVANCE => {}
                    REC_KIND_COMPACT_MARKER => {
                        if index > last_index {
                            last_index = index;
                        }
                        if payload_buf.len() >= 8 {
                            let c = u64::from_le_bytes(payload_buf[0..8].try_into().unwrap());
                            compacted_up_to = compacted_up_to.max(c);
                            disk_offsets.retain(|&idx, _| idx > compacted_up_to);
                        }
                    }
                    _ => break,
                }
            }
            drop(reader);

            if valid_offset < file_len {
                file.set_len(valid_offset)?;
                file.sync_data()?;
            }
            file.seek(SeekFrom::End(0))?;
            valid_offset
        };

        let (buffered_file, group_commit) = match mode {
            DurabilityMode::InMemory => (None, None),
            DurabilityMode::WalBuffered => (Some(file), None),
            DurabilityMode::WalFdatasyncGroupCommit => (None, Some(GroupCommitHandle::new(file))),
        };

        Ok(Self {
            #[cfg(test)]
            before_append: Default::default(),
            mode,
            state_dir: Some(dir),
            wal_path: Some(wal_path),
            inner: Mutex::new(WalState {
                term,
                last_index,
                compacted_up_to,
                entries: BTreeMap::new(),
                disk_offsets,
                disk_write_offset,
                buffered_file,
                buffered_poisoned: None,
                #[cfg(test)]
                fail_buffered_write_after: None,
                #[cfg(test)]
                fail_buffered_truncate: false,
            }),
            group_commit,
        })
    }

    pub fn mode(&self) -> DurabilityMode {
        self.mode
    }

    pub fn wal_path(&self) -> Option<&Path> {
        self.wal_path.as_deref()
    }

    /// `fdatasync` calls made by group commit since open (`0` in the other modes).
    pub fn sync_count(&self) -> u64 {
        self.commit_stats().map_or(0, |st| st.syncs)
    }

    /// Group-commit counters since open (`None` in the other modes).
    pub fn commit_stats(&self) -> Option<CommitStats> {
        self.group_commit.as_ref().map(GroupCommitHandle::stats)
    }

    /// Benchmarks only: sleep `delay` after every group-commit `fdatasync`, to stand in for a
    /// slower disk on one that syncs for free (tmpfs).
    #[doc(hidden)]
    pub fn set_bench_sync_delay(&self, delay: Duration) {
        if let Some(gc) = &self.group_commit {
            gc.extra_sync_ns.store(nanos(delay), Ordering::Relaxed);
        }
    }

    /// Fail the next `n` group-commit syncs; a failed batch's repair counts as one.
    #[cfg(test)]
    pub(crate) fn fail_next_syncs(&self, n: u32) {
        let gc = self.group_commit.as_ref().expect("group-commit mode");
        gc.fail_syncs.store(n, Ordering::Relaxed);
    }

    /// Succeed on the next `skip` buffered WAL writes, then fail the following write with an I/O
    /// error. When `fail_truncate` is true, truncating the written prefix back also fails.
    #[cfg(test)]
    pub(crate) fn fail_buffered_write_after(&self, skip: usize, fail_truncate: bool) {
        assert_eq!(self.mode, DurabilityMode::WalBuffered, "buffered mode");
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.fail_buffered_write_after = Some(skip);
        guard.fail_buffered_truncate = fail_truncate;
    }
}

enum ReadOutcome {
    Full,
    Eof,
    Truncated,
}

fn read_exact_or_eof<R: Read>(file: &mut R, buf: &mut [u8]) -> Result<ReadOutcome, DataError> {
    let mut off = 0usize;
    while off < buf.len() {
        match file.read(&mut buf[off..]) {
            Ok(0) => {
                return Ok(if off == 0 {
                    ReadOutcome::Eof
                } else {
                    ReadOutcome::Truncated
                });
            }
            Ok(n) => off += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    Ok(ReadOutcome::Full)
}

fn sync_parent_dir(dir: &Path) -> Result<(), DataError> {
    #[cfg(unix)]
    {
        let dir_file = File::open(dir)?;
        dir_file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

fn write_buffered_record(
    state: &mut WalState,
    kind: u8,
    index: u64,
    term: u64,
    payload: &[u8],
) -> Result<(), DataError> {
    write_buffered_record_parts(state, kind, index, term, &[], payload)
}

fn write_buffered_record_parts(
    state: &mut WalState,
    kind: u8,
    index: u64,
    term: u64,
    prefix: &[u8],
    payload: &[u8],
) -> Result<(), DataError> {
    if let Some(ref err) = state.buffered_poisoned {
        return Err(DataError::Io(format!(
            "WAL buffered writer poisoned: {err}"
        )));
    }
    #[cfg(test)]
    if let Some(remaining) = state.fail_buffered_write_after {
        if remaining == 0 {
            state.fail_buffered_write_after = None;
            let msg = "injected buffered WAL write failure".to_string();
            state.buffered_poisoned = Some(msg.clone());
            return Err(DataError::Io(msg));
        }
        state.fail_buffered_write_after = Some(remaining - 1);
    }
    if let Some(ref mut f) = state.buffered_file {
        let hdr = encode_record_header_parts(kind, index, term, prefix, payload);
        let hdr_prefix_len = WAL_RECORD_HEADER_LEN + prefix.len();
        let total = hdr_prefix_len + payload.len();
        let res = if total <= STACK_WAL_WRITE_SMALL {
            let mut stack_buf = [0u8; STACK_WAL_WRITE_SMALL];
            stack_buf[..WAL_RECORD_HEADER_LEN].copy_from_slice(&hdr);
            if !prefix.is_empty() {
                stack_buf[WAL_RECORD_HEADER_LEN..hdr_prefix_len].copy_from_slice(prefix);
            }
            stack_buf[hdr_prefix_len..total].copy_from_slice(payload);
            f.write_all(&stack_buf[..total])
        } else if total <= STACK_WAL_WRITE_MAX {
            let mut stack_buf = [0u8; STACK_WAL_WRITE_MAX];
            stack_buf[..WAL_RECORD_HEADER_LEN].copy_from_slice(&hdr);
            if !prefix.is_empty() {
                stack_buf[WAL_RECORD_HEADER_LEN..hdr_prefix_len].copy_from_slice(prefix);
            }
            stack_buf[hdr_prefix_len..total].copy_from_slice(payload);
            f.write_all(&stack_buf[..total])
        } else if prefix.len() <= 39 {
            let mut combined_hdr = [0u8; 64];
            combined_hdr[..WAL_RECORD_HEADER_LEN].copy_from_slice(&hdr);
            if !prefix.is_empty() {
                combined_hdr[WAL_RECORD_HEADER_LEN..hdr_prefix_len].copy_from_slice(prefix);
            }
            write_all_vectored_pair(f, &combined_hdr[..hdr_prefix_len], payload)
        } else {
            let mut combined = Vec::with_capacity(hdr_prefix_len);
            combined.extend_from_slice(&hdr);
            combined.extend_from_slice(prefix);
            write_all_vectored_pair(f, &combined, payload)
        };
        if let Err(e) = res {
            let msg = e.to_string();
            state.buffered_poisoned = Some(msg.clone());
            return Err(DataError::Io(msg));
        }
    }
    Ok(())
}

/// Truncate the buffered WAL file back to `len`, seek to `len`, and verify the resulting length.
fn truncate_buffered_file(state: &mut WalState, len: u64) -> std::io::Result<()> {
    #[cfg(test)]
    if state.fail_buffered_truncate {
        state.fail_buffered_truncate = false;
        return Err(std::io::Error::other(
            "injected buffered WAL truncate failure",
        ));
    }
    let file = state
        .buffered_file
        .as_mut()
        .ok_or_else(|| std::io::Error::other("buffered WAL file missing"))?;
    file.set_len(len)?;
    file.seek(SeekFrom::Start(len))?;
    let actual = file.metadata()?.len();
    if actual != len {
        return Err(std::io::Error::other(format!(
            "WAL length after truncate is {actual}, expected {len}"
        )));
    }
    Ok(())
}

/// Read all `REC_KIND_ENTRY` records with `index >= from_index` from `wal_path` starting at
/// `start_offset` (bounded by `max_offset`).
fn read_disk_entries_from(
    wal_path: &Path,
    start_offset: u64,
    max_offset: u64,
    from_index: u64,
) -> Result<Vec<DataLogEntry>, DataError> {
    let mut file = File::open(wal_path)?;
    file.seek(SeekFrom::Start(start_offset))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut pos = start_offset;
    let mut rec_hdr = [0u8; WAL_RECORD_HEADER_LEN];
    let mut out = Vec::new();
    while pos < max_offset {
        match read_exact_or_eof(&mut reader, &mut rec_hdr)? {
            ReadOutcome::Full => {}
            ReadOutcome::Eof | ReadOutcome::Truncated => break,
        }
        let kind = rec_hdr[0];
        let index = u64::from_le_bytes(rec_hdr[1..9].try_into().unwrap());
        let rec_term = u64::from_le_bytes(rec_hdr[9..17].try_into().unwrap());
        let payload_len = u32::from_le_bytes(rec_hdr[17..21].try_into().unwrap()) as usize;
        let expected_crc = u32::from_le_bytes(rec_hdr[21..25].try_into().unwrap());
        let rec_len = (WAL_RECORD_HEADER_LEN + payload_len) as u64;
        if payload_len > MAX_WAL_RECORD_PAYLOAD || pos.saturating_add(rec_len) > max_offset {
            break;
        }
        let mut payload = vec![0u8; payload_len];
        match read_exact_or_eof(&mut reader, &mut payload)? {
            ReadOutcome::Full => {}
            ReadOutcome::Eof | ReadOutcome::Truncated => break,
        }
        let actual_crc = record_crc(kind, index, rec_term, &payload);
        if actual_crc != expected_crc {
            return Err(DataError::InternalError(format!(
                "WAL CRC32C mismatch reading index {index} at offset {pos}"
            )));
        }
        pos += rec_len;
        if kind == REC_KIND_ENTRY && index >= from_index {
            out.push(DataLogEntry {
                index,
                term: LeaderTerm(rec_term),
                payload,
            });
        }
    }
    Ok(out)
}

impl DataLog for LocalWalDataLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        let (idx, sync_seq) = self.append_enqueue(payload)?;
        self.wait_synced(sync_seq)?;
        Ok(idx)
    }

    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        #[cfg(test)]
        if let (Some(hook), Some(&opcode)) = (self.before_append.get(), payload.first()) {
            hook(opcode);
        }
        self.append_enqueue_prefixed(&[], payload)
    }

    fn append_enqueue_prefixed(
        &self,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<(u64, u64), DataError> {
        let total_payload_len = prefix.len().saturating_add(payload.len());
        if total_payload_len > MAX_WAL_RECORD_PAYLOAD {
            return Err(DataError::InvalidArgument(format!(
                "WAL record payload {total_payload_len} exceeds max {MAX_WAL_RECORD_PAYLOAD}"
            )));
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next_idx = guard.last_index + 1;
        let term = guard.term;
        let sync_seq = match self.mode {
            DurabilityMode::InMemory => {
                let mut combined = Vec::with_capacity(total_payload_len);
                if !prefix.is_empty() {
                    combined.extend_from_slice(prefix);
                }
                combined.extend_from_slice(payload);
                guard.entries.insert(
                    next_idx,
                    DataLogEntry {
                        index: next_idx,
                        term,
                        payload: combined,
                    },
                );
                0
            }
            DurabilityMode::WalBuffered => {
                write_buffered_record_parts(
                    &mut guard,
                    REC_KIND_ENTRY,
                    next_idx,
                    term.0,
                    prefix,
                    payload,
                )?;
                let rec_off = guard.disk_write_offset;
                guard.disk_offsets.insert(next_idx, rec_off);
                guard.disk_write_offset += (WAL_RECORD_HEADER_LEN + total_payload_len) as u64;
                0
            }
            DurabilityMode::WalFdatasyncGroupCommit => {
                let gc = self
                    .group_commit
                    .as_ref()
                    .expect("group_commit present in WalFdatasyncGroupCommit mode");
                let seq =
                    gc.enqueue_record_parts(REC_KIND_ENTRY, next_idx, term.0, prefix, payload)?;
                let rec_off = guard.disk_write_offset;
                guard.disk_offsets.insert(next_idx, rec_off);
                guard.disk_write_offset += (WAL_RECORD_HEADER_LEN + total_payload_len) as u64;
                seq
            }
        };
        guard.last_index = next_idx;
        Ok((next_idx, sync_seq))
    }

    fn append_batch_enqueue(
        &self,
        payloads: &[Vec<u8>],
    ) -> Result<(Vec<u64>, u64), BatchEnqueueError> {
        if payloads.is_empty() {
            return Ok((Vec::new(), 0));
        }
        for p in payloads {
            if p.len() > MAX_WAL_RECORD_PAYLOAD {
                return Err(BatchEnqueueError::all(DataError::InvalidArgument(format!(
                    "WAL record payload {} exceeds max {MAX_WAL_RECORD_PAYLOAD}",
                    p.len()
                ))));
            }
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let term = guard.term;
        let first_idx = guard.last_index + 1;
        let mut indices = Vec::with_capacity(payloads.len());
        for i in 0..payloads.len() {
            indices.push(first_idx + i as u64);
        }

        let sync_seq = match self.mode {
            DurabilityMode::InMemory => {
                for (&idx, p) in indices.iter().zip(payloads.iter()) {
                    guard.entries.insert(
                        idx,
                        DataLogEntry {
                            index: idx,
                            term,
                            payload: p.clone(),
                        },
                    );
                }
                0
            }
            DurabilityMode::WalBuffered => {
                if let Some(ref err) = guard.buffered_poisoned {
                    return Err(BatchEnqueueError::all(DataError::Io(format!(
                        "WAL buffered writer poisoned: {err}"
                    ))));
                }
                let start_offset = guard.disk_write_offset;
                for (pos, (&idx, p)) in indices.iter().zip(payloads.iter()).enumerate() {
                    if let Err(err) =
                        write_buffered_record(&mut guard, REC_KIND_ENTRY, idx, term.0, p)
                    {
                        for &written_idx in &indices[..pos] {
                            guard.disk_offsets.remove(&written_idx);
                        }
                        guard.disk_write_offset = start_offset;
                        if pos == 0 {
                            let _ = truncate_buffered_file(&mut guard, start_offset);
                            return Err(BatchEnqueueError::all(err));
                        }
                        return match truncate_buffered_file(&mut guard, start_offset) {
                            Ok(()) => Err(BatchEnqueueError::all(err)),
                            Err(repair) => {
                                let combined = format!(
                                    "{err} (cutting the batch off the log failed: {repair})"
                                );
                                guard.buffered_poisoned = Some(combined.clone());
                                Err(BatchEnqueueError {
                                    written_prefix: pos,
                                    error: DataError::Io(combined),
                                })
                            }
                        };
                    }
                    let rec_off = guard.disk_write_offset;
                    guard.disk_offsets.insert(idx, rec_off);
                    guard.disk_write_offset += (WAL_RECORD_HEADER_LEN + p.len()) as u64;
                }
                0
            }
            DurabilityMode::WalFdatasyncGroupCommit => {
                let gc = self
                    .group_commit
                    .as_ref()
                    .expect("group_commit present in WalFdatasyncGroupCommit mode");
                let seq = gc.enqueue_records_batch(first_idx, term.0, payloads)?;
                for (&idx, p) in indices.iter().zip(payloads.iter()) {
                    let rec_off = guard.disk_write_offset;
                    guard.disk_offsets.insert(idx, rec_off);
                    guard.disk_write_offset += (WAL_RECORD_HEADER_LEN + p.len()) as u64;
                }
                seq
            }
        };
        guard.last_index = first_idx + (payloads.len() as u64) - 1;
        Ok((indices, sync_seq))
    }

    fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(sync_token)?;
        }
        Ok(())
    }

    fn synced_token(&self) -> Option<u64> {
        self.group_commit
            .as_ref()
            .map(GroupCommitHandle::synced_seq_fast)
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        let (indices, sync_seq) = self
            .append_batch_enqueue(payloads)
            .map_err(BatchEnqueueError::into_data_error)?;
        self.wait_synced(sync_seq)?;
        Ok(indices)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        if self.mode == DurabilityMode::InMemory {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(guard
                .entries
                .range(from_index..)
                .map(|(_, e)| e.clone())
                .collect());
        }
        let wal_path = self
            .wal_path
            .as_ref()
            .expect("wal_path present for disk-backed WAL");
        loop {
            let wait_seq = {
                let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref err) = guard.buffered_poisoned {
                    return Err(DataError::Io(format!(
                        "WAL buffered writer poisoned: {err}"
                    )));
                }
                if from_index > guard.last_index {
                    return Ok(Vec::new());
                }
                let Some((_, &start_off)) = guard.disk_offsets.range(from_index..).next() else {
                    return Ok(Vec::new());
                };
                if let Some(ref gc) = self.group_commit {
                    let cur_seq = gc.current_sync_seq()?;
                    if !gc.is_synced(cur_seq)? {
                        Some(cur_seq)
                    } else {
                        return read_disk_entries_from(
                            wal_path,
                            start_off,
                            guard.disk_write_offset,
                            from_index,
                        );
                    }
                } else {
                    return read_disk_entries_from(
                        wal_path,
                        start_off,
                        guard.disk_write_offset,
                        from_index,
                    );
                }
            };
            if let Some(seq) = wait_seq
                && let Some(ref gc) = self.group_commit
            {
                gc.wait_synced(seq)?;
            }
        }
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).term
    }

    fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        let sync_seq = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if term.0 <= guard.term.0 {
                return Ok(guard.term);
            }
            let idx = guard.last_index;
            let sync_seq = match self.mode {
                DurabilityMode::InMemory => 0,
                DurabilityMode::WalBuffered => {
                    write_buffered_record(&mut guard, REC_KIND_TERM_ADVANCE, idx, term.0, &[])?;
                    guard.disk_write_offset += WAL_RECORD_HEADER_LEN as u64;
                    0
                }
                DurabilityMode::WalFdatasyncGroupCommit => {
                    let gc = self.group_commit.as_ref().expect("group_commit present");
                    let seq = gc.enqueue_record(REC_KIND_TERM_ADVANCE, idx, term.0, &[])?;
                    guard.disk_write_offset += WAL_RECORD_HEADER_LEN as u64;
                    seq
                }
            };
            guard.term = term;
            sync_seq
        };

        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(sync_seq)?;
        }
        Ok(term)
    }

    fn last_index(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_index
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        static COMPACT_SEQ: AtomicU64 = AtomicU64::new(0);

        // Hold `self.inner` across the ENTIRE pause_and_drain -> temp write/sync -> rename ->
        // parent-dir sync -> gc.resume(new_file) transition so NO concurrent `append()` can ever
        // enqueue onto or write to the old unlinked WAL file!
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = guard.buffered_poisoned {
            return Err(DataError::Io(format!(
                "WAL buffered writer poisoned: {err}"
            )));
        }

        let effective = up_to_index.min(guard.last_index);
        if effective <= guard.compacted_up_to {
            return Ok(());
        }

        if let Some(ref gc) = self.group_commit {
            gc.pause_and_drain()?;
        }

        type CompactSwapResult = (Option<File>, BTreeMap<u64, u64>, u64);
        let mut renamed = false;
        let swap_res = (|| -> Result<CompactSwapResult, DataError> {
            let (Some(dir), Some(wal_path)) = (&self.state_dir, &self.wal_path) else {
                return Ok((None, BTreeMap::new(), 0));
            };

            let surviving = if let Some((_, &start_off)) =
                guard.disk_offsets.range((effective + 1)..).next()
            {
                read_disk_entries_from(wal_path, start_off, guard.disk_write_offset, effective + 1)?
            } else {
                Vec::new()
            };

            let mut new_offsets = BTreeMap::new();
            let mut new_write_offset = 0u64;

            let seq = COMPACT_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = dir.join(format!(".data.wal.compact.{}.{seq}", std::process::id()));
            let write_res = (|| -> Result<(), DataError> {
                {
                    let mut tmp = OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(&tmp_path)?;
                    tmp.write_all(&encode_wal_file_header())?;
                    new_write_offset = WAL_FILE_HEADER_LEN as u64;

                    let mut marker_buf = Vec::new();
                    encode_record_into(
                        &mut marker_buf,
                        REC_KIND_COMPACT_MARKER,
                        guard.last_index,
                        guard.term.0,
                        &effective.to_le_bytes(),
                    )?;
                    tmp.write_all(&marker_buf)?;
                    new_write_offset += marker_buf.len() as u64;

                    let mut rec_buf = Vec::new();
                    for entry in &surviving {
                        rec_buf.clear();
                        encode_record_into(
                            &mut rec_buf,
                            REC_KIND_ENTRY,
                            entry.index,
                            entry.term.0,
                            &entry.payload,
                        )?;
                        new_offsets.insert(entry.index, new_write_offset);
                        tmp.write_all(&rec_buf)?;
                        new_write_offset += rec_buf.len() as u64;
                    }
                    tmp.sync_all()?;
                }
                fs::rename(&tmp_path, wal_path)?;
                renamed = true;
                sync_parent_dir(dir)?;
                Ok(())
            })();

            if let Err(err) = write_res {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }

            let mut reopened = OpenOptions::new().read(true).write(true).open(wal_path)?;
            reopened.seek(SeekFrom::End(0))?;
            if self.mode == DurabilityMode::WalBuffered {
                guard.buffered_file = Some(reopened);
                Ok((None, new_offsets, new_write_offset))
            } else {
                Ok((Some(reopened), new_offsets, new_write_offset))
            }
        })();

        match swap_res {
            Ok((new_file, new_offsets, new_write_offset)) => {
                guard.compacted_up_to = effective;
                if self.mode == DurabilityMode::InMemory {
                    guard.entries.retain(|&idx, _| idx > effective);
                } else {
                    guard.disk_offsets = new_offsets;
                    guard.disk_write_offset = new_write_offset;
                }
                if let Some(ref gc) = self.group_commit {
                    gc.resume(new_file);
                }
                Ok(())
            }
            Err(err) if renamed => {
                // The old file is unlinked and the offsets no longer match the new one.
                let msg = format!("WAL compaction failed after rename: {err}");
                guard.buffered_poisoned = Some(msg.clone());
                if let Some(ref gc) = self.group_commit {
                    gc.poison(msg);
                }
                Err(err)
            }
            Err(err) => {
                if let Some(ref gc) = self.group_commit {
                    gc.resume(None);
                }
                Err(err)
            }
        }
    }

    fn flush(&self) -> Result<(), DataError> {
        let sync_seq = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref err) = guard.buffered_poisoned {
                return Err(DataError::Io(format!(
                    "WAL buffered writer poisoned: {err}"
                )));
            }
            if let Some(ref mut f) = guard.buffered_file {
                f.flush()?;
                f.sync_data()?;
            }
            if let Some(ref gc) = self.group_commit {
                gc.current_sync_seq()?
            } else {
                0
            }
        };
        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(sync_seq)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;

    /// Joins every handle, failing instead of hanging when a wakeup is lost.
    fn join_all<T>(handles: Vec<thread::JoinHandle<T>>) -> Vec<thread::Result<T>> {
        let deadline = Instant::now() + Duration::from_secs(60);
        handles
            .into_iter()
            .map(|h| {
                while !h.is_finished() {
                    assert!(
                        Instant::now() < deadline,
                        "a writer was still blocked after 60 s"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                h.join()
            })
            .collect()
    }

    /// A fresh directory, removed on drop so a failing test leaves nothing behind.
    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl std::ops::Deref for TempDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }
    fn fresh_dir(tag: &str) -> TempDir {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-wal-unit-{tag}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).expect("create unit dir");
        TempDir(dir)
    }

    #[test]
    fn unsupported_wal_versions_are_rejected() {
        let dir = fresh_dir("version");
        let wal = dir.join("data.wal");
        {
            let log =
                LocalWalDataLog::open(&*dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
            log.append(b"record").unwrap();
        }
        let mut bytes = fs::read(&wal).unwrap();
        assert_eq!(bytes[4..6], DATA_WAL_VERSION.to_le_bytes());

        for bad_ver in [1u16, 2u16, DATA_WAL_VERSION + 1] {
            bytes[4..6].copy_from_slice(&bad_ver.to_le_bytes());
            fs::write(&wal, &bytes).unwrap();
            let err =
                LocalWalDataLog::open(&*dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap_err();
            assert!(
                err.to_string().contains("unsupported WAL version"),
                "ver {bad_ver}: {err}"
            );
        }
    }

    fn rw_file(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .expect("open wal")
    }

    impl GroupCommitHandle {
        fn panic_next_round(&self) {
            self.panic_in_lead.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn group_commit_io_error_permanently_poisons_committer() {
        let dir = fresh_dir("poison");
        let path = dir.join("readonly.wal");
        fs::write(&path, b"RVDW\x01\x00\x00\x00\x00\x00\x00\x00").expect("seed wal");
        // Open read-only so the leader's write_all fails with EBADF!
        let ro_file = OpenOptions::new().read(true).open(&path).expect("open ro");
        let gc = GroupCommitHandle::new(ro_file);

        let seq1 = gc.enqueue(b"record-1").expect("first enqueue succeeds");
        let err1 = gc.wait_synced(seq1).unwrap_err();
        assert!(
            matches!(err1, DataError::Timeout(_)),
            "a read-only file cannot be truncated either, so the outcome is unknown: {err1:?}"
        );

        // Subsequent enqueue MUST be rejected immediately (never silently advance past failure!).
        let err2 = gc.enqueue(b"record-2").unwrap_err();
        assert!(
            matches!(err2, DataError::Io(_)),
            "expected permanent poison Io error, got {err2:?}"
        );
    }

    #[test]
    fn group_commit_wait_synced_rejects_unissued_token() {
        let dir = fresh_dir("unissued");
        let gc = GroupCommitHandle::new(rw_file(&dir.join("wal.bin")));
        let seq = gc.enqueue(b"one").unwrap();
        let err = gc.wait_synced(seq + 5).unwrap_err();
        assert!(matches!(err, DataError::InternalError(_)), "{err:?}");
        gc.wait_synced(seq).unwrap();
        assert_eq!(gc.synced_seq_fast(), seq);
    }

    /// Every writer checks, as `wait_synced` returns, that its record is already in the file;
    /// returns `(writes, syncs)`.
    fn concurrent_writers_land_in_token_order(threads: u32, per_thread: u32) -> (u64, u64) {
        let dir = fresh_dir("concurrent");
        let path = dir.join("wal.bin");
        let gc = Arc::new(GroupCommitHandle::new(rw_file(&path)));
        let handles = (0..threads)
            .map(|tid| {
                let (gc, path) = (gc.clone(), path.clone());
                thread::spawn(move || {
                    (0..per_thread)
                        .map(|i| {
                            let mut chunk = [0u8; 8];
                            chunk[..4].copy_from_slice(&tid.to_le_bytes());
                            chunk[4..].copy_from_slice(&i.to_le_bytes());
                            let seq = gc.enqueue(&chunk).unwrap();
                            gc.wait_synced(seq).unwrap();
                            assert!(gc.synced_seq_fast() >= seq);
                            assert!(fs::metadata(&path).unwrap().len() >= seq * 8);
                            seq
                        })
                        .collect::<Vec<u64>>()
                })
            })
            .collect();
        let tokens: Vec<Vec<u64>> = join_all(handles).into_iter().map(|r| r.unwrap()).collect();
        let total = u64::from(threads * per_thread);
        assert_eq!(gc.synced_seq_fast(), total);
        let stats = gc.stats();
        assert_eq!(stats.records, total);

        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len() as u64, total * 8);
        let file_seqs: Vec<u64> = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|ch| {
                let tid = u32::from_le_bytes(ch[..4].try_into().unwrap());
                let i = u32::from_le_bytes(ch[4..].try_into().unwrap());
                tokens[tid as usize][i as usize]
            })
            .collect();
        assert_eq!(file_seqs, (1..=total).collect::<Vec<_>>());
        drop(gc);
        (total, stats.syncs)
    }

    #[test]
    fn group_commit_concurrent_writers_land_in_token_order_and_share_syncs() {
        let (total, syncs) = concurrent_writers_land_in_token_order(16, 200);
        assert!(syncs < total, "{syncs} syncs for {total} writes");
    }

    /// Two writers with no think time: the leader keeps finishing as the other arrives.
    #[test]
    fn group_commit_two_writers_trading_leadership_lose_no_wakeup() {
        concurrent_writers_land_in_token_order(2, 1_000);
    }

    fn write_and_wait(gc: &GroupCommitHandle, records: usize) {
        let mut seq = 0;
        for _ in 0..records {
            seq = gc.enqueue(b"x").unwrap();
        }
        gc.wait_synced(seq).unwrap();
    }

    #[test]
    fn group_commit_lone_writer_bursts_share_one_sync_and_never_wait_for_company() {
        let dir = fresh_dir("lone");
        let gc = GroupCommitHandle::new(rw_file(&dir.join("wal.bin")));
        for (done, burst) in [1, 16, 1, 3, 1, 1, 8, 1].into_iter().enumerate() {
            write_and_wait(&gc, burst);
            assert_eq!(gc.stats().syncs, done as u64 + 1);
        }
        let stats = gc.stats();
        assert_eq!((stats.coalesces, stats.gaps), (0, 0));
    }

    #[test]
    fn group_commit_stops_waiting_for_company_two_syncs_after_it_leaves() {
        let dir = fresh_dir("company");
        let gc = Arc::new(GroupCommitHandle::new(rw_file(&dir.join("wal.bin"))));
        let writers = (0..8)
            .map(|_| {
                let gc = gc.clone();
                thread::spawn(move || (0..50).for_each(|_| write_and_wait(&gc, 1)))
            })
            .collect();
        join_all(writers).into_iter().for_each(|r| r.unwrap());
        let before = gc.stats().coalesces;
        (0..10).for_each(|_| write_and_wait(&gc, 1));
        let waited = gc.stats().coalesces - before;
        assert!(waited <= 2, "lone writer waited for company {waited} times");
    }

    #[test]
    fn group_commit_writes_the_same_wal_bytes_as_the_buffered_writer() {
        let wal_bytes = |mode| {
            let dir = fresh_dir("format");
            {
                let log = LocalWalDataLog::open(&*dir, mode).unwrap();
                log.append(b"one").unwrap();
                log.append_enqueue_prefixed(b"pre", b"fixed").unwrap();
                log.append_batch(&[b"a".to_vec(), vec![7u8; 5_000]])
                    .unwrap();
                log.advance_leader_term(LeaderTerm(9)).unwrap();
                log.append(b"").unwrap();
                log.flush().unwrap();
            }
            fs::read(dir.join("data.wal")).unwrap()
        };
        let buffered = wal_bytes(DurabilityMode::WalBuffered);
        assert_eq!(&buffered[..6], b"RVDW\x03\x00");
        assert_eq!(wal_bytes(DurabilityMode::WalFdatasyncGroupCommit), buffered);
    }

    /// The leader's write into a pipe succeeds and its `fdatasync` fails with `EINVAL`.
    #[cfg(target_os = "linux")]
    #[test]
    fn group_commit_failed_sync_fails_every_waiter_and_never_advances() {
        let dir = fresh_dir("fail-after-ok");
        let path = dir.join("wal.bin");
        let gc = Arc::new(GroupCommitHandle::new(rw_file(&path)));
        let ok_seq = gc.enqueue(b"durable").unwrap();
        gc.wait_synced(ok_seq).unwrap();

        let (mut pipe_out, pipe_in) = std::io::pipe().unwrap();
        gc.pause_and_drain().unwrap();
        gc.resume(Some(File::from(std::os::fd::OwnedFd::from(pipe_in))));
        let waiters = (0..8)
            .map(|_| {
                let gc = gc.clone();
                thread::spawn(move || gc.enqueue(b"lost").and_then(|seq| gc.wait_synced(seq)))
            })
            .collect();
        for res in join_all(waiters) {
            let err = res.unwrap().unwrap_err();
            assert!(
                matches!(err, DataError::Io(_) | DataError::Timeout(_)),
                "{err:?}"
            );
            assert!(err.to_string().contains("os error 22"), "{err}");
        }
        assert_eq!(gc.synced_seq_fast(), ok_seq);
        assert!(gc.current_sync_seq().is_err());
        assert!(gc.enqueue(b"later").is_err());
        assert!(gc.pause_and_drain().is_err());
        drop(gc);
        let mut written = Vec::new();
        pipe_out.read_to_end(&mut written).unwrap();
        assert!(
            !written.is_empty() && written.chunks(4).all(|c| c == b"lost"),
            "{written:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"durable");
    }

    fn fail_every_later_write(gc: &GroupCommitHandle, path: &Path) {
        gc.pause_and_drain().unwrap();
        gc.resume(Some(OpenOptions::new().read(true).open(path).unwrap()));
    }

    #[test]
    fn group_commit_token_synced_before_a_failed_batch_still_waits_ok() {
        let dir = fresh_dir("synced-then-fail");
        let path = dir.join("wal.bin");
        let gc = GroupCommitHandle::new(rw_file(&path));
        let ok_seq = gc.enqueue(b"durable").unwrap();
        gc.wait_synced(ok_seq).unwrap();

        fail_every_later_write(&gc, &path);
        let lost = gc.enqueue(b"lost").unwrap();
        assert!(gc.wait_synced(lost).is_err());
        gc.wait_synced(ok_seq).unwrap();
        assert!(gc.is_synced(ok_seq).unwrap());
        assert!(gc.wait_synced(lost).is_err());
        assert!(gc.is_synced(lost).is_err());
        drop(gc);
        assert_eq!(fs::read(&path).unwrap(), b"durable");
    }

    #[test]
    fn group_commit_leader_panic_poisons_the_log_and_wakes_every_waiter() {
        let dir = fresh_dir("leader-panic");
        let path = dir.join("wal.bin");
        let gc = Arc::new(GroupCommitHandle::new(rw_file(&path)));
        let ok_seq = gc.enqueue(b"durable").unwrap();
        gc.wait_synced(ok_seq).unwrap();

        gc.panic_next_round();
        let enqueued = Arc::new(Barrier::new(8));
        let writers = (0..8)
            .map(|_| {
                let (gc, enqueued) = (gc.clone(), enqueued.clone());
                thread::spawn(move || {
                    let seq = gc.enqueue(b"lost").unwrap();
                    enqueued.wait();
                    gc.wait_synced(seq)
                })
            })
            .collect();
        let results = join_all(writers);
        assert_eq!(
            results.iter().filter(|r| r.is_err()).count(),
            1,
            "the leading writer panics"
        );
        for res in results.into_iter().flatten() {
            assert!(matches!(res, Err(DataError::Io(_))), "{res:?}");
        }
        assert_eq!(gc.synced_seq_fast(), ok_seq);
        gc.wait_synced(ok_seq).unwrap();
        assert!(gc.current_sync_seq().is_err());
        assert!(gc.enqueue(b"later").is_err());
        assert!(gc.pause_and_drain().is_err());
        drop(gc);
        assert_eq!(fs::read(&path).unwrap(), b"durable");
    }

    #[test]
    fn group_commit_pause_holds_leaders_until_resume_installs_new_file() {
        let dir = fresh_dir("pause");
        let old_path = dir.join("old.bin");
        let new_path = dir.join("new.bin");
        let gc = Arc::new(GroupCommitHandle::new(rw_file(&old_path)));
        let a = gc.enqueue(b"A").unwrap();
        gc.pause_and_drain().unwrap();
        assert_eq!(gc.synced_seq_fast(), a);
        assert_eq!(fs::read(&old_path).unwrap(), b"A");

        let b = gc.enqueue(b"B").unwrap();
        let waiter = {
            let gc = gc.clone();
            thread::spawn(move || gc.wait_synced(b))
        };
        thread::sleep(Duration::from_millis(50));
        assert_eq!(gc.synced_seq_fast(), a, "a leader ran while paused");
        gc.resume(Some(rw_file(&new_path)));
        for res in join_all(vec![waiter]) {
            res.unwrap().unwrap();
        }
        drop(gc);
        assert_eq!(fs::read(&old_path).unwrap(), b"A");
        assert_eq!(fs::read(&new_path).unwrap(), b"B");
    }

    fn payloads(dir: &Path) -> Vec<Vec<u8>> {
        let log = LocalWalDataLog::open(dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        log.replay_from(1)
            .unwrap()
            .into_iter()
            .map(|e| e.payload)
            .collect()
    }

    /// `fails` syncs fail on purpose after `kept` is durable; returns the errors of the
    /// failed write and of one refused after it, and the WAL length before the failure.
    fn fail_after_kept(dir: &Path, fails: u32, batch: &[Vec<u8>]) -> (DataError, DataError, u64) {
        let log = LocalWalDataLog::open(dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        log.append(b"kept").unwrap();
        let len = fs::metadata(dir.join("data.wal")).unwrap().len();
        log.fail_next_syncs(fails);
        let failed = log.append_batch(batch).unwrap_err();
        let refused = log.append(b"refused").unwrap_err();
        (failed, refused, len)
    }

    #[test]
    fn failed_sync_is_cut_off_the_log_and_reported_not_applied() {
        let dir = fresh_dir("cut-off");
        let (failed, refused, len) = fail_after_kept(&dir, 1, &[b"lost".to_vec()]);
        assert!(matches!(failed, DataError::Io(_)), "{failed:?}");
        assert!(failed.to_string().contains("injected"), "{failed}");
        assert!(matches!(refused, DataError::Io(_)), "{refused:?}");
        assert_eq!(fs::metadata(dir.join("data.wal")).unwrap().len(), len);
        assert_eq!(payloads(&dir), [b"kept".to_vec()]);
    }

    #[test]
    fn failed_sync_that_cannot_be_cut_off_is_reported_outcome_unknown() {
        let dir = fresh_dir("unknown");
        let (failed, refused, _) = fail_after_kept(&dir, 2, &[b"maybe".to_vec()]);
        assert!(matches!(failed, DataError::Timeout(_)), "{failed:?}");
        assert!(failed.to_string().contains("outcome unknown"), "{failed}");
        assert!(matches!(refused, DataError::Io(_)), "{refused:?}");
        assert_eq!(payloads(&dir), [b"kept".to_vec(), b"maybe".to_vec()]);
    }

    #[test]
    fn torn_tail_of_a_failed_batch_is_dropped_on_restart() {
        let dir = fresh_dir("torn");
        let batch = [b"whole".to_vec(), vec![7u8; 64]];
        let (failed, _, _) = fail_after_kept(&dir, 2, &batch);
        assert!(matches!(failed, DataError::Timeout(_)), "{failed:?}");
        let wal = dir.join("data.wal");
        let torn_len = fs::metadata(&wal).unwrap().len() - 30;
        OpenOptions::new()
            .write(true)
            .open(&wal)
            .unwrap()
            .set_len(torn_len)
            .unwrap();

        let whole = [b"kept".to_vec(), b"whole".to_vec()];
        {
            let log = LocalWalDataLog::open(&dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
            assert!(fs::metadata(&wal).unwrap().len() < torn_len);
            assert_eq!(log.last_index(), 2);
            assert_eq!(log.append(b"after").unwrap(), 3);
        }
        assert_eq!(payloads(&dir), [&whole[..], &[b"after".to_vec()]].concat());
    }

    #[test]
    fn buffered_mid_batch_failure_truncates_written_prefix_and_reports_not_applied() {
        let dir = fresh_dir("buffered-truncate");
        let log = LocalWalDataLog::open(&*dir, DurabilityMode::WalBuffered).unwrap();
        log.append(b"kept").unwrap();
        let wal = dir.join("data.wal");
        let len_before = fs::metadata(&wal).unwrap().len();

        log.fail_buffered_write_after(1, false);
        let batch_err = log
            .append_batch_enqueue(&[b"first".to_vec(), b"second".to_vec()])
            .unwrap_err();
        assert_eq!(batch_err.written_prefix, 0);
        assert!(matches!(batch_err.error, DataError::Io(_)), "{batch_err:?}");
        assert!(matches!(batch_err.error_for_record(0), DataError::Io(_)));
        assert!(matches!(batch_err.error_for_record(1), DataError::Io(_)));

        let refused = log.append(b"refused").unwrap_err();
        assert!(matches!(refused, DataError::Io(_)), "{refused:?}");
        assert_eq!(fs::metadata(&wal).unwrap().len(), len_before);
        drop(log);

        assert_eq!(payloads(&dir), [b"kept".to_vec()]);
    }

    #[test]
    fn buffered_mid_batch_failure_when_truncate_fails_reports_prefix_timeout() {
        let dir = fresh_dir("buffered-truncate-fail");
        let log = LocalWalDataLog::open(&*dir, DurabilityMode::WalBuffered).unwrap();
        log.append(b"kept").unwrap();

        log.fail_buffered_write_after(1, true);
        let batch_err = log
            .append_batch_enqueue(&[b"first".to_vec(), b"second".to_vec()])
            .unwrap_err();
        assert_eq!(batch_err.written_prefix, 1);
        let first_err = batch_err.error_for_record(0);
        let second_err = batch_err.error_for_record(1);
        assert!(matches!(first_err, DataError::Timeout(_)), "{first_err:?}");
        assert!(first_err.outcome_unknown());
        assert!(matches!(second_err, DataError::Io(_)), "{second_err:?}");
        assert!(matches!(batch_err.into_data_error(), DataError::Timeout(_)));

        let refused = log.append(b"refused").unwrap_err();
        assert!(matches!(refused, DataError::Io(_)), "{refused:?}");
        drop(log);

        assert_eq!(payloads(&dir), [b"kept".to_vec(), b"first".to_vec()]);
    }

    #[test]
    fn default_batch_enqueue_reports_written_prefix_on_mid_batch_failure() {
        struct FailOnSecond {
            inner: LocalWalDataLog,
            calls: AtomicU64,
        }
        impl DataLog for FailOnSecond {
            fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
                if self.calls.fetch_add(1, Ordering::Relaxed) == 1 {
                    return Err(DataError::Io("injected second record failure".into()));
                }
                self.inner.append(payload)
            }
            fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
                self.append_batch_enqueue(payloads)
                    .map(|(indices, _)| indices)
                    .map_err(BatchEnqueueError::into_data_error)
            }
            fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
                self.inner.replay_from(from_index)
            }
            fn leader_term(&self) -> LeaderTerm {
                self.inner.leader_term()
            }
            fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
                self.inner.advance_leader_term(term)
            }
            fn last_index(&self) -> u64 {
                self.inner.last_index()
            }
            fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
                self.inner.compact_up_to(up_to_index)
            }
            fn flush(&self) -> Result<(), DataError> {
                self.inner.flush()
            }
        }

        let log = FailOnSecond {
            inner: LocalWalDataLog::in_memory(),
            calls: AtomicU64::new(0),
        };
        let err = log
            .append_batch_enqueue(&[b"a".to_vec(), b"b".to_vec(), b"c".to_vec()])
            .unwrap_err();
        assert_eq!(err.written_prefix, 1);
        assert!(matches!(err.error_for_record(0), DataError::Timeout(_)));
        assert!(matches!(err.error_for_record(1), DataError::Io(_)));
        assert!(matches!(err.error_for_record(2), DataError::Io(_)));
    }
}
