//! Replicated log abstraction ([`DataLog`]) and group-commit CRC32C WAL ([`LocalWalDataLog`]).
//!
//! Mirrors `rvisor-infra-log::raft::ReplicatedLog` so `rvisor-infra-data` can bind directly onto
//! Raft once integrated while delivering high-throughput local durability today via a dedicated
//! group-commit `fdatasync` coalescing thread.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, ErrorKind, IoSlice, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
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

/// Current binary WAL file format version.
pub const DATA_WAL_VERSION: u16 = 1;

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
    /// Append CRC32C-checksummed records and coalesce concurrent durable writers onto a single
    /// background `fdatasync` thread.
    #[default]
    WalFdatasyncGroupCommit,
}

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

/// Abstract append-only replicated log mirroring `rvisor-infra-log::raft::ReplicatedLog`.
pub trait DataLog: Send + Sync {
    /// Append a single serialized state-machine command and return its 1-based index.
    fn append(&self, payload: &[u8]) -> Result<u64, DataError>;

    /// Enqueue a single serialized state-machine command into the WAL without blocking on disk
    /// sync yet, returning `(log_index, sync_token)` for [`Self::wait_synced`].
    ///
    /// Allows callers to coalesce concurrent durable writers onto a single group-commit `fdatasync`
    /// while preserving strict WAL ordering.
    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        let idx = self.append(payload)?;
        Ok((idx, 0))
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

    /// Enqueue a batch of serialized state-machine commands into the WAL without blocking on disk
    /// sync yet, returning `(log_indices, sync_token)` for [`Self::wait_synced`].
    fn append_batch_enqueue(&self, payloads: &[Vec<u8>]) -> Result<(Vec<u64>, u64), DataError> {
        let mut indices = Vec::with_capacity(payloads.len());
        let mut max_tok = 0u64;
        for payload in payloads {
            let (idx, tok) = self.append_enqueue(payload)?;
            indices.push(idx);
            max_tok = max_tok.max(tok);
        }
        Ok((indices, max_tok))
    }

    /// Block until the `sync_token` returned by [`Self::append_enqueue`] is durably persisted.
    fn wait_synced(&self, _sync_token: u64) -> Result<(), DataError> {
        Ok(())
    }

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

    /// Return a serialized state-machine snapshot `(applied_index, snapshot_bytes)` if this log
    /// maintains a compacted checkpoint (such as [`crate::RaftDataLog`] backed by
    /// [`crate::DataRaftStateMachine`]).
    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        Ok(None)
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
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn poisoned_err(err: &str) -> DataError {
    DataError::Io(format!(
        "WAL group-commit committer poisoned after I/O failure: {err}"
    ))
}

struct PendingWrites {
    bytes: Vec<u8>,
    /// Enqueue calls buffered in `bytes`.
    enqueues: u64,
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
}

struct LeaderIo {
    file: File,
    buf: Vec<u8>,
    recent_enqueues: [u64; 2],
    disjoint_target: u64,
    last_sync: Duration,
    syncs: u64,
}

/// Leader/follower group commit: the first waiter to find no sync in flight writes and syncs
/// everything pending on its own thread; waiters arriving meanwhile queue and are synced by the
/// next leader. Lock order: `io` before `pending`; `sync` is never held with either.
struct GroupCommitHandle {
    pending: Mutex<PendingWrites>,
    pending_cv: Condvar,
    sync: Mutex<SyncProgress>,
    sync_cv: Condvar,
    io: Mutex<LeaderIo>,
    synced_seq_atomic: AtomicU64,
    poisoned_atomic: AtomicBool,
}

impl GroupCommitHandle {
    fn new(file: File) -> Self {
        Self {
            pending: Mutex::new(PendingWrites {
                bytes: Vec::with_capacity(64 * 1024),
                enqueues: 0,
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
            }),
            sync_cv: Condvar::new(),
            io: Mutex::new(LeaderIo {
                file,
                buf: Vec::with_capacity(64 * 1024),
                recent_enqueues: [1, 1],
                disjoint_target: 0,
                last_sync: Duration::ZERO,
                syncs: 0,
            }),
            synced_seq_atomic: AtomicU64::new(0),
            poisoned_atomic: AtomicBool::new(false),
        }
    }

    fn push(&self, len: usize, encode: impl FnOnce(&mut Vec<u8>)) -> Result<u64, DataError> {
        let mut q = lock(&self.pending);
        if let Some(ref err) = q.poisoned {
            return Err(poisoned_err(err));
        }
        q.bytes.reserve(len);
        encode(&mut q.bytes);
        q.enqueues += 1;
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
        match s.poisoned {
            Some(ref err) => Err(poisoned_err(err)),
            None => Ok(s.synced_seq >= target_seq),
        }
    }

    /// Block until `target_seq` is durable, leading the sync when none is in flight.
    /// Never returns `Ok(())` once poisoned.
    fn wait_synced(&self, target_seq: u64) -> Result<(), DataError> {
        if target_seq == 0 {
            return Ok(());
        }
        if self.synced_seq_fast() >= target_seq && !self.poisoned_atomic.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut s = lock(&self.sync);
        loop {
            if let Some(ref err) = s.poisoned {
                return Err(DataError::Io(format!(
                    "WAL group-commit fsync failed: {err}"
                )));
            }
            if s.synced_seq >= target_seq {
                return Ok(());
            }
            if s.leading || s.paused {
                s = self.wait_sync_cv(s);
                continue;
            }
            s.leading = true;
            drop(s);
            let led_seq = self.lead();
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
    ) -> MutexGuard<'a, SyncProgress> {
        s.waiters += 1;
        s = self.sync_cv.wait(s).unwrap_or_else(|e| e.into_inner());
        s.waiters -= 1;
        s
    }

    /// Write and sync everything pending; the caller has set `sync.leading`. Returns the
    /// newest token the batch covered.
    fn lead(&self) -> u64 {
        let mut io_guard = lock(&self.io);
        let io = &mut *io_guard;
        let target = io.recent_enqueues[0]
            .max(io.recent_enqueues[1])
            .max(std::mem::take(&mut io.disjoint_target));
        let (seq, enqueues, mut err) = {
            let mut q = lock(&self.pending);
            if target > 1 && q.enqueues < target && q.bytes.len() < COALESCE_FLUSH_BYTES {
                q = self.coalesce(q, target, io.last_sync);
            }
            io.buf.clear();
            std::mem::swap(&mut io.buf, &mut q.bytes);
            (
                q.next_seq,
                std::mem::take(&mut q.enqueues),
                q.poisoned.clone(),
            )
        };
        if err.is_none() && !io.buf.is_empty() {
            io.syncs += 1;
            let started = Instant::now();
            let res = io
                .file
                .write_all(&io.buf)
                .and_then(|()| io.file.sync_data());
            io.last_sync = started.elapsed();
            err = res.err().map(|e| e.to_string());
        }
        io.recent_enqueues = [io.recent_enqueues[1], enqueues.max(1)];
        let arrived = {
            let mut q = lock(&self.pending);
            if let Some(ref msg) = err {
                q.poisoned.get_or_insert_with(|| msg.clone());
            }
            q.enqueues
        };
        if arrived > 0 {
            io.disjoint_target = enqueues.saturating_add(arrived);
        }
        drop(io_guard);
        let wake = {
            let mut s = lock(&self.sync);
            match err {
                None => {
                    if seq > s.synced_seq {
                        s.synced_seq = seq;
                        self.synced_seq_atomic.store(seq, Ordering::Release);
                    }
                }
                Some(msg) => {
                    s.poisoned.get_or_insert(msg);
                    self.poisoned_atomic.store(true, Ordering::Release);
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

    /// Hold the batch open for bounded settle/idle windows while recent batches show more
    /// concurrent writers than are queued, so split waves share one `fdatasync`. Never waits
    /// longer than the last sync took: past that, a second sync is cheaper than the wait.
    fn coalesce<'a>(
        &self,
        mut q: MutexGuard<'a, PendingWrites>,
        target: u64,
        last_sync: Duration,
    ) -> MutexGuard<'a, PendingWrites> {
        let now = Instant::now();
        let hard_deadline = now + HARD_COALESCE_CAP.min(last_sync);
        let mut idle_deadline = now + INITIAL_SETTLE_WAIT;
        let mut seen = q.enqueues;
        q.leader_waiting = true;
        while q.enqueues < target && q.bytes.len() < COALESCE_FLUSH_BYTES && q.poisoned.is_none() {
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
            if q.enqueues > seen {
                seen = q.enqueues;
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
            s = self.wait_sync_cv(s);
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
        self.poisoned_atomic.store(true, Ordering::Release);
        self.resume(None);
    }

    /// Let leaders run again, optionally on a freshly compacted file.
    fn resume(&self, new_file: Option<File>) {
        if let Some(f) = new_file {
            lock(&self.io).file = f;
        }
        lock(&self.sync).paused = false;
        self.sync_cv.notify_all();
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

#[allow(clippy::large_enum_variant)]
enum Committer {
    Leader(GroupCommitHandle),
    Thread(ThreadGroupCommit),
}

macro_rules! committer_fwd {
    ($self:ident, $c:ident => $e:expr) => {
        match $self {
            Committer::Leader($c) => $e,
            Committer::Thread($c) => $e,
        }
    };
}

impl Committer {
    fn open(file: File) -> Self {
        if std::env::var_os("RVISOR_DATA_WAL_COMMITTER").is_some_and(|v| v == "thread") {
            Self::Thread(ThreadGroupCommit::spawn(file))
        } else {
            Self::Leader(GroupCommitHandle::new(file))
        }
    }
    fn enqueue_record(
        &self,
        kind: u8,
        index: u64,
        term: u64,
        payload: &[u8],
    ) -> Result<u64, DataError> {
        committer_fwd!(self, c => c.enqueue_record(kind, index, term, payload))
    }
    fn enqueue_record_parts(
        &self,
        kind: u8,
        index: u64,
        term: u64,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<u64, DataError> {
        committer_fwd!(self, c => c.enqueue_record_parts(kind, index, term, prefix, payload))
    }
    fn enqueue_records_batch(
        &self,
        first_index: u64,
        term: u64,
        payloads: &[Vec<u8>],
    ) -> Result<u64, DataError> {
        committer_fwd!(self, c => c.enqueue_records_batch(first_index, term, payloads))
    }
    fn current_sync_seq(&self) -> Result<u64, DataError> {
        committer_fwd!(self, c => c.current_sync_seq())
    }
    fn synced_seq_fast(&self) -> u64 {
        committer_fwd!(self, c => c.synced_seq_fast())
    }
    fn is_synced(&self, target_seq: u64) -> Result<bool, DataError> {
        committer_fwd!(self, c => c.is_synced(target_seq))
    }
    fn wait_synced(&self, target_seq: u64) -> Result<(), DataError> {
        committer_fwd!(self, c => c.wait_synced(target_seq))
    }
    fn pause_and_drain(&self) -> Result<(), DataError> {
        committer_fwd!(self, c => c.pause_and_drain())
    }
    fn poison(&self, msg: String) {
        committer_fwd!(self, c => c.poison(msg))
    }
    fn resume(&self, new_file: Option<File>) {
        committer_fwd!(self, c => c.resume(new_file))
    }
}

struct GroupCommitEnqueueState {
    pending_bytes: Vec<u8>,
    /// Number of distinct writer enqueue calls currently buffered in `pending_bytes`.
    pending_enqueues: u64,
    /// Monotonic sequence incremented on EVERY `enqueue()` (entries, term advances, markers).
    next_sync_seq: u64,
    /// Permanent poison error once `write_all` or `sync_data` fails; never cleared until reopen.
    poisoned_error: Option<String>,
    stop: bool,
    pause_requested: bool,
    paused: bool,
    replacement_file: Option<File>,
}

struct GroupCommitSyncState {
    /// Highest `sync_seq` durably written + `fdatasync`ed to disk.
    synced_seq: u64,
    poisoned_error: Option<String>,
    stop: bool,
    paused: bool,
}

/// Decoupled enqueue vs sync-waiter mutexes so woken writers exiting `synced_cv.wait()` NEVER
/// contend on the same mutex as newly arriving writers calling `enqueue_record()` or the
/// committer sleeping on `commit_cv.wait_timeout()`. Never nested (deadlock-free by construction).
struct GroupCommitShared {
    enqueue_mu: Mutex<GroupCommitEnqueueState>,
    commit_cv: Condvar,
    sync_mu: Mutex<GroupCommitSyncState>,
    synced_cv: Condvar,
    synced_seq_atomic: AtomicU64,
    poisoned_atomic: AtomicBool,
}

struct ThreadGroupCommit {
    shared: Arc<GroupCommitShared>,
    thread: Option<JoinHandle<()>>,
}

impl ThreadGroupCommit {
    fn spawn(mut file: File) -> Self {
        let shared = Arc::new(GroupCommitShared {
            enqueue_mu: Mutex::new(GroupCommitEnqueueState {
                pending_bytes: Vec::with_capacity(64 * 1024),
                pending_enqueues: 0,
                next_sync_seq: 0,
                poisoned_error: None,
                stop: false,
                pause_requested: false,
                paused: false,
                replacement_file: None,
            }),
            commit_cv: Condvar::new(),
            sync_mu: Mutex::new(GroupCommitSyncState {
                synced_seq: 0,
                poisoned_error: None,
                stop: false,
                paused: false,
            }),
            synced_cv: Condvar::new(),
            synced_seq_atomic: AtomicU64::new(0),
            poisoned_atomic: AtomicBool::new(false),
        });
        let bg = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rvisor-data-wal-gc".into())
            .spawn(move || {
                let mut local_buf = Vec::with_capacity(64 * 1024);
                let mut recent_enqueues = [1u64, 1u64];
                let mut disjoint_target = 0u64;
                loop {
                    let (batch_seq, batch_enqueues, should_stop) = {
                        let mut q = bg.enqueue_mu.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(new_file) = q.replacement_file.take() {
                                file = new_file;
                            }
                            if q.poisoned_error.is_some() {
                                // Permanently poisoned: never write or advance synced_seq again.
                                if q.pause_requested && !q.paused {
                                    q.paused = true;
                                    drop(q);
                                    {
                                        let mut s =
                                            bg.sync_mu.lock().unwrap_or_else(|e| e.into_inner());
                                        s.paused = true;
                                    }
                                    bg.synced_cv.notify_all();
                                    q = bg.enqueue_mu.lock().unwrap_or_else(|e| e.into_inner());
                                    continue;
                                }
                                if q.stop {
                                    break (None, 0, true);
                                }
                                q = bg.commit_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if q.paused && q.pause_requested {
                                // Stay paused until resume() installs the replacement file and
                                // clears pause_requested; never drain pending_bytes while paused.
                                if q.stop {
                                    break (None, 0, true);
                                }
                                q = bg.commit_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if !q.pending_bytes.is_empty() {
                                // Self-synchronizing disjoint-wave group-commit coalescing:
                                // - Single-writer `1c P=1` (`target <= 1`): ZERO delay.
                                // - Multi-writer (`target > 1`): wait up to bounded settle/idle
                                //   windows until `pending_enqueues >= target` or
                                //   `COALESCE_FLUSH_BYTES` is reached, merging concurrent writers
                                //   and any split waves into 1 single `fdatasync`.
                                let peak_recent = recent_enqueues[0].max(recent_enqueues[1]);
                                let target = peak_recent.max(disjoint_target);
                                disjoint_target = 0;
                                if target > 1
                                    && q.pending_enqueues < target
                                    && q.pending_bytes.len() < COALESCE_FLUSH_BYTES
                                    && !q.pause_requested
                                    && !q.stop
                                {
                                    let now = Instant::now();
                                    let hard_deadline = now + HARD_COALESCE_CAP;
                                    let mut idle_deadline = now + INITIAL_SETTLE_WAIT;
                                    let mut seen_enq = q.pending_enqueues;
                                    while q.pending_enqueues < target
                                        && q.pending_bytes.len() < COALESCE_FLUSH_BYTES
                                        && !q.pause_requested
                                        && !q.stop
                                        && q.poisoned_error.is_none()
                                    {
                                        let cur = Instant::now();
                                        let deadline = hard_deadline.min(idle_deadline);
                                        if cur >= deadline {
                                            break;
                                        }
                                        let (next_q, wait_res) = bg
                                            .commit_cv
                                            .wait_timeout(
                                                q,
                                                deadline.saturating_duration_since(cur),
                                            )
                                            .unwrap_or_else(|e| e.into_inner());
                                        q = next_q;
                                        if q.pending_enqueues > seen_enq {
                                            seen_enq = q.pending_enqueues;
                                            idle_deadline = Instant::now() + IDLE_GAP_WAIT;
                                        } else if wait_res.timed_out() {
                                            break;
                                        }
                                    }
                                    if q.poisoned_error.is_some() {
                                        continue;
                                    }
                                }
                                local_buf.clear();
                                std::mem::swap(&mut local_buf, &mut q.pending_bytes);
                                let enq = q.pending_enqueues.max(1);
                                q.pending_enqueues = 0;
                                let seq = q.next_sync_seq;
                                break (Some(seq), enq, false);
                            }
                            if q.pause_requested {
                                q.paused = true;
                                drop(q);
                                {
                                    let mut s =
                                        bg.sync_mu.lock().unwrap_or_else(|e| e.into_inner());
                                    s.paused = true;
                                }
                                bg.synced_cv.notify_all();
                                q = bg.enqueue_mu.lock().unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if q.stop {
                                break (None, 0, true);
                            }
                            q = bg.commit_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };

                    if should_stop {
                        break;
                    }

                    if let Some(seq) = batch_seq {
                        let res = file.write_all(&local_buf).and_then(|()| file.sync_data());
                        recent_enqueues = [recent_enqueues[1], batch_enqueues];

                        // Sample `pending_enqueues` under `enqueue_mu` BEFORE releasing
                        // `synced_seq` and waking `batch_enqueues` writers: any writers already
                        // queued here are strictly disjoint from `batch_enqueues`!
                        let err_msg = res.as_ref().err().map(ToString::to_string);
                        let arrived_during_sync = {
                            let mut q = bg.enqueue_mu.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(ref msg) = err_msg {
                                q.poisoned_error = Some(msg.clone());
                            }
                            q.pending_enqueues
                        };
                        if arrived_during_sync > 0 {
                            disjoint_target = batch_enqueues.saturating_add(arrived_during_sync);
                        }
                        {
                            let mut s = bg.sync_mu.lock().unwrap_or_else(|e| e.into_inner());
                            match err_msg {
                                None => {
                                    if seq > s.synced_seq {
                                        s.synced_seq = seq;
                                        bg.synced_seq_atomic.store(seq, Ordering::Release);
                                    }
                                }
                                Some(msg) => {
                                    s.poisoned_error = Some(msg);
                                    bg.poisoned_atomic.store(true, Ordering::Release);
                                }
                            }
                        }
                        bg.synced_cv.notify_all();
                    }
                }
            })
            .expect("spawn data WAL group-commit thread");

        Self {
            shared,
            thread: Some(thread),
        }
    }

    /// Encode one record directly into `pending_bytes` (zero intermediate buffer allocation).
    fn enqueue_record(
        &self,
        kind: u8,
        index: u64,
        term: u64,
        payload: &[u8],
    ) -> Result<u64, DataError> {
        self.enqueue_record_parts(kind, index, term, &[], payload)
    }

    /// Encode one prefixed record directly into `pending_bytes` (zero intermediate allocation).
    fn enqueue_record_parts(
        &self,
        kind: u8,
        index: u64,
        term: u64,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<u64, DataError> {
        let hdr = encode_record_header_parts(kind, index, term, prefix, payload);
        let mut q = self
            .shared
            .enqueue_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = q.poisoned_error {
            return Err(DataError::Io(format!(
                "WAL group-commit committer poisoned after I/O failure: {err}"
            )));
        }
        if q.stop {
            return Err(DataError::Draining(
                "WAL group-commit committer stopped".into(),
            ));
        }
        q.pending_bytes
            .reserve(WAL_RECORD_HEADER_LEN + prefix.len() + payload.len());
        q.pending_bytes.extend_from_slice(&hdr);
        if !prefix.is_empty() {
            q.pending_bytes.extend_from_slice(prefix);
        }
        q.pending_bytes.extend_from_slice(payload);
        q.pending_enqueues += 1;
        q.next_sync_seq += 1;
        let seq = q.next_sync_seq;
        drop(q);
        self.shared.commit_cv.notify_one();
        Ok(seq)
    }

    /// Encode a contiguous batch of `REC_KIND_ENTRY` records directly into `pending_bytes` under
    /// one lock acquisition and one committer wake-up.
    fn enqueue_records_batch(
        &self,
        first_index: u64,
        term: u64,
        payloads: &[Vec<u8>],
    ) -> Result<u64, DataError> {
        let mut headers = Vec::with_capacity(payloads.len());
        let mut total_bytes = 0usize;
        for (i, payload) in payloads.iter().enumerate() {
            let idx = first_index + i as u64;
            headers.push(encode_record_header(REC_KIND_ENTRY, idx, term, payload));
            total_bytes += WAL_RECORD_HEADER_LEN + payload.len();
        }
        let mut q = self
            .shared
            .enqueue_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = q.poisoned_error {
            return Err(DataError::Io(format!(
                "WAL group-commit committer poisoned after I/O failure: {err}"
            )));
        }
        if q.stop {
            return Err(DataError::Draining(
                "WAL group-commit committer stopped".into(),
            ));
        }
        q.pending_bytes.reserve(total_bytes);
        for (hdr, payload) in headers.iter().zip(payloads.iter()) {
            q.pending_bytes.extend_from_slice(hdr);
            q.pending_bytes.extend_from_slice(payload);
        }
        q.pending_enqueues += 1;
        q.next_sync_seq += 1;
        let seq = q.next_sync_seq;
        drop(q);
        self.shared.commit_cv.notify_one();
        Ok(seq)
    }

    /// Return the latest enqueued `sync_seq` (for `flush()`).
    fn current_sync_seq(&self) -> Result<u64, DataError> {
        let q = self
            .shared
            .enqueue_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = q.poisoned_error {
            return Err(DataError::Io(format!(
                "WAL group-commit committer poisoned after I/O failure: {err}"
            )));
        }
        Ok(q.next_sync_seq)
    }

    /// Lock-free read of the highest durably synced `sync_seq` (`0` if none yet).
    #[inline]
    fn synced_seq_fast(&self) -> u64 {
        self.shared.synced_seq_atomic.load(Ordering::Acquire)
    }

    /// Non-blocking check whether `synced_seq >= target_seq`.
    fn is_synced(&self, target_seq: u64) -> Result<bool, DataError> {
        if !self.shared.poisoned_atomic.load(Ordering::Acquire)
            && self.shared.synced_seq_atomic.load(Ordering::Acquire) >= target_seq
        {
            return Ok(true);
        }
        let s = self
            .shared
            .sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = s.poisoned_error {
            return Err(DataError::Io(format!(
                "WAL group-commit committer poisoned after I/O failure: {err}"
            )));
        }
        Ok(s.synced_seq >= target_seq)
    }

    /// Block until `synced_seq >= target_seq`.
    /// Never returns `Ok(())` if stopped or poisoned before `target_seq` is synced!
    fn wait_synced(&self, target_seq: u64) -> Result<(), DataError> {
        if target_seq == 0 {
            return Ok(());
        }
        if self.shared.synced_seq_atomic.load(Ordering::Acquire) >= target_seq
            && !self.shared.poisoned_atomic.load(Ordering::Acquire)
        {
            return Ok(());
        }
        let mut s = self
            .shared
            .sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while s.synced_seq < target_seq && s.poisoned_error.is_none() && !s.stop {
            s = self
                .shared
                .synced_cv
                .wait(s)
                .unwrap_or_else(|e| e.into_inner());
        }
        if let Some(ref err) = s.poisoned_error {
            return Err(DataError::Io(format!(
                "WAL group-commit fsync failed: {err}"
            )));
        }
        if s.synced_seq < target_seq {
            return Err(DataError::Draining(
                "WAL group-commit thread stopped before fsync completed".into(),
            ));
        }
        Ok(())
    }

    /// Flush all queued bytes and pause the committer thread while compacting/swapping the file.
    /// Caller MUST hold `LocalWalDataLog::inner` so no concurrent `enqueue` occurs while draining.
    fn pause_and_drain(&self) -> Result<(), DataError> {
        {
            let mut q = self
                .shared
                .enqueue_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref err) = q.poisoned_error {
                return Err(DataError::Io(format!("WAL committer poisoned: {err}")));
            }
            if q.stop {
                return Err(DataError::Draining("WAL committer stopped".into()));
            }
            q.pause_requested = true;
        }
        self.shared.commit_cv.notify_one();

        let err_outcome = {
            let mut s = self
                .shared
                .sync_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while !s.paused && s.poisoned_error.is_none() && !s.stop {
                s = self
                    .shared
                    .synced_cv
                    .wait(s)
                    .unwrap_or_else(|e| e.into_inner());
            }
            if let Some(err) = s.poisoned_error.clone() {
                s.paused = false;
                Some(DataError::Io(format!("WAL drain failed: {err}")))
            } else if s.stop {
                s.paused = false;
                Some(DataError::Draining(
                    "WAL committer stopped during compaction drain".into(),
                ))
            } else {
                None
            }
        };
        if let Some(err) = err_outcome {
            {
                let mut q = self
                    .shared
                    .enqueue_mu
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                q.pause_requested = false;
                q.paused = false;
            }
            self.shared.commit_cv.notify_one();
            return Err(err);
        }
        Ok(())
    }

    /// Permanently fail every pending and future sync, then release a paused committer.
    fn poison(&self, msg: String) {
        {
            let mut q = self
                .shared
                .enqueue_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            q.poisoned_error = Some(msg.clone());
        }
        {
            let mut s = self
                .shared
                .sync_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            s.poisoned_error = Some(msg);
            self.shared.poisoned_atomic.store(true, Ordering::Release);
        }
        self.shared.synced_cv.notify_all();
        self.resume(None);
    }

    /// Resume the committer thread, optionally installing a freshly compacted file handle.
    fn resume(&self, new_file: Option<File>) {
        {
            let mut s = self
                .shared
                .sync_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            s.paused = false;
        }
        {
            let mut q = self
                .shared
                .enqueue_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(f) = new_file {
                q.replacement_file = Some(f);
            }
            q.pause_requested = false;
            q.paused = false;
        }
        self.shared.commit_cv.notify_one();
    }
}

impl Drop for ThreadGroupCommit {
    fn drop(&mut self) {
        {
            let mut q = self
                .shared
                .enqueue_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            q.pause_requested = false;
            q.paused = false;
            q.stop = true;
        }
        {
            let mut s = self
                .shared
                .sync_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            s.stop = true;
        }
        self.shared.commit_cv.notify_all();
        self.shared.synced_cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Durable local CRC32C WAL implementing [`DataLog`] with in-memory, buffered, and group-commit
/// `fdatasync` modes.
pub struct LocalWalDataLog {
    mode: DurabilityMode,
    state_dir: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    inner: Mutex<WalState>,
    group_commit: Option<Committer>,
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
            DurabilityMode::WalFdatasyncGroupCommit => (None, Some(Committer::open(file))),
        };

        Ok(Self {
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

    fn append_batch_enqueue(&self, payloads: &[Vec<u8>]) -> Result<(Vec<u64>, u64), DataError> {
        if payloads.is_empty() {
            return Ok((Vec::new(), 0));
        }
        for p in payloads {
            if p.len() > MAX_WAL_RECORD_PAYLOAD {
                return Err(DataError::InvalidArgument(format!(
                    "WAL record payload {} exceeds max {MAX_WAL_RECORD_PAYLOAD}",
                    p.len()
                )));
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
                for (&idx, p) in indices.iter().zip(payloads.iter()) {
                    write_buffered_record(&mut guard, REC_KIND_ENTRY, idx, term.0, p)?;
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
        self.group_commit.as_ref().map(Committer::synced_seq_fast)
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        let (indices, sync_seq) = self.append_batch_enqueue(payloads)?;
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

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-wal-unit-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create unit dir");
        dir
    }

    #[test]
    fn group_commit_io_error_permanently_poisons_committer() {
        let dir = fresh_dir("poison");
        let path = dir.join("readonly.wal");
        fs::write(&path, b"RVDW\x01\x00\x00\x00\x00\x00\x00\x00").expect("seed wal");
        // Open read-only so write_all fails with EBADF in the committer thread!
        let ro_file = OpenOptions::new().read(true).open(&path).expect("open ro");
        let gc = GroupCommitHandle::new(ro_file);

        let seq1 = gc.enqueue(b"record-1").expect("first enqueue succeeds");
        let err1 = gc.wait_synced(seq1).unwrap_err();
        assert!(
            matches!(err1, DataError::Io(_)),
            "expected Io error on failed write, got {err1:?}"
        );

        // Subsequent enqueue MUST be rejected immediately (never silently advance past failure!).
        let err2 = gc.enqueue(b"record-2").unwrap_err();
        assert!(
            matches!(err2, DataError::Io(_)),
            "expected permanent poison Io error, got {err2:?}"
        );

        drop(gc);
        let _ = fs::remove_dir_all(&dir);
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

    #[test]
    fn group_commit_wait_synced_rejects_unissued_token() {
        let dir = fresh_dir("unissued");
        let gc = GroupCommitHandle::new(rw_file(&dir.join("wal.bin")));
        let seq = gc.enqueue(b"one").unwrap();
        let err = gc.wait_synced(seq + 5).unwrap_err();
        assert!(matches!(err, DataError::InternalError(_)), "{err:?}");
        assert_eq!(gc.synced_seq_fast(), seq);
        gc.wait_synced(seq).unwrap();
        drop(gc);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_commit_concurrent_writers_land_in_token_order_and_share_syncs() {
        const THREADS: u32 = 16;
        const PER_THREAD: u32 = 200;
        let dir = fresh_dir("concurrent");
        let path = dir.join("wal.bin");
        let gc = GroupCommitHandle::new(rw_file(&path));
        let tokens: Vec<Vec<u64>> = thread::scope(|s| {
            let handles: Vec<_> = (0..THREADS)
                .map(|tid| {
                    let gc = &gc;
                    s.spawn(move || {
                        (0..PER_THREAD)
                            .map(|i| {
                                let mut chunk = [0u8; 8];
                                chunk[..4].copy_from_slice(&tid.to_le_bytes());
                                chunk[4..].copy_from_slice(&i.to_le_bytes());
                                let seq = gc.enqueue(&chunk).unwrap();
                                gc.wait_synced(seq).unwrap();
                                assert!(gc.synced_seq_fast() >= seq);
                                seq
                            })
                            .collect()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let total = u64::from(THREADS * PER_THREAD);
        assert_eq!(gc.synced_seq_fast(), total);
        let syncs = lock(&gc.io).syncs;
        assert!(syncs < total, "{syncs} syncs for {total} writes");

        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len() as u64, total * 8);
        let file_seqs: Vec<u64> = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| {
                let tid = u32::from_le_bytes(c[..4].try_into().unwrap());
                let i = u32::from_le_bytes(c[4..].try_into().unwrap());
                tokens[tid as usize][i as usize]
            })
            .collect();
        assert_eq!(file_seqs, (1..=total).collect::<Vec<_>>());
        drop(gc);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_commit_failed_sync_fails_every_waiter_and_never_advances() {
        let dir = fresh_dir("fail-after-ok");
        let path = dir.join("wal.bin");
        let gc = GroupCommitHandle::new(rw_file(&path));
        let ok_seq = gc.enqueue(b"durable").unwrap();
        gc.wait_synced(ok_seq).unwrap();

        gc.pause_and_drain().unwrap();
        gc.resume(Some(OpenOptions::new().read(true).open(&path).unwrap()));
        let results: Vec<Result<(), DataError>> = thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let gc = &gc;
                    s.spawn(move || gc.enqueue(b"lost").and_then(|seq| gc.wait_synced(seq)))
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for res in results {
            assert!(matches!(res, Err(DataError::Io(_))), "{res:?}");
        }
        assert_eq!(gc.synced_seq_fast(), ok_seq);
        assert!(gc.wait_synced(ok_seq).is_err());
        assert!(gc.current_sync_seq().is_err());
        assert!(gc.enqueue(b"later").is_err());
        assert!(gc.pause_and_drain().is_err());
        drop(gc);
        assert_eq!(fs::read(&path).unwrap(), b"durable");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_commit_pause_holds_leaders_until_resume_installs_new_file() {
        let dir = fresh_dir("pause");
        let old_path = dir.join("old.bin");
        let new_path = dir.join("new.bin");
        let gc = GroupCommitHandle::new(rw_file(&old_path));
        let a = gc.enqueue(b"A").unwrap();
        gc.pause_and_drain().unwrap();
        assert_eq!(gc.synced_seq_fast(), a);
        assert_eq!(fs::read(&old_path).unwrap(), b"A");

        let b = gc.enqueue(b"B").unwrap();
        thread::scope(|s| {
            let waiter = s.spawn(|| gc.wait_synced(b));
            thread::sleep(Duration::from_millis(50));
            assert_eq!(gc.synced_seq_fast(), a, "a leader ran while paused");
            gc.resume(Some(rw_file(&new_path)));
            waiter.join().unwrap().unwrap();
        });
        assert_eq!(fs::read(&old_path).unwrap(), b"A");
        assert_eq!(fs::read(&new_path).unwrap(), b"B");
        drop(gc);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod committer_bench {
    use super::*;

    fn run(name: &str, threads: usize, think_us: u64, payload: usize, committer: Committer) {
        const OPS: usize = 1_000;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-wal-committer-bench-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wal.bin");
        let c = committer(&path);
        let payload = vec![0u8; payload];
        let t0 = Instant::now();
        let mut lats: Vec<u64> = thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    s.spawn(|| {
                        let mut lats = Vec::with_capacity(OPS);
                        for _ in 0..OPS {
                            let t = Instant::now();
                            let seq = c.enqueue_record(REC_KIND_ENTRY, 1, 1, &payload).unwrap();
                            c.wait_synced(seq).unwrap();
                            lats.push(t.elapsed().as_nanos() as u64);
                            if think_us > 0 {
                                thread::sleep(Duration::from_micros(think_us));
                            }
                        }
                        lats
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        let elapsed = t0.elapsed();
        lats.sort_unstable();
        println!(
            "  {name:<6} threads={threads:<2} think={think_us:>2}us record={:>4}B {:>9.0} ops/s  p50={:>7.1}us  p99={:>8.1}us",
            payload.len(),
            lats.len() as f64 / elapsed.as_secs_f64(),
            lats[lats.len() / 2] as f64 / 1e3,
            lats[lats.len() * 99 / 100] as f64 / 1e3,
        );
        drop(c);
        let _ = fs::remove_dir_all(&dir);
    }

    type Committer = fn(&Path) -> super::Committer;

    fn open(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .unwrap()
    }

    /// In-process WAL committer cost with no server or socket: one enqueue + `wait_synced` per
    /// op, `think` sleeps between ops per thread. Point `TMPDIR` at tmpfs to take `fdatasync`
    /// out of the measurement.
    #[test]
    #[ignore = "benchmark: cargo test --release -p rvisor-infra-data --lib committer_bench -- --ignored --nocapture"]
    fn bench_thread_vs_leader_committer() {
        for (threads, think_us) in [(1, 0), (16, 0), (16, 50)] {
            for payload in [64, 5_000] {
                run("thread", threads, think_us, payload, |p| {
                    super::Committer::Thread(ThreadGroupCommit::spawn(open(p)))
                });
                run("leader", threads, think_us, payload, |p| {
                    super::Committer::Leader(GroupCommitHandle::new(open(p)))
                });
            }
        }
    }
}
