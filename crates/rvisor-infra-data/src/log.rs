//! Replicated log abstraction ([`DataLog`]) and group-commit CRC32C WAL ([`LocalWalDataLog`]).
//!
//! Mirrors `rvisor-infra-log::raft::ReplicatedLog` so `rvisor-infra-data` can bind directly onto
//! Raft once integrated while delivering high-throughput local durability today via a dedicated
//! group-commit `fdatasync` coalescing thread.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use rvisor_protocol::LeaderTerm;

use crate::error::DataError;
use crate::util::crc32c_update;

/// Binary magic bytes at the start of a local data WAL file (`"RVDW"`).
pub const DATA_WAL_MAGIC: [u8; 4] = *b"RVDW";

/// Current binary WAL file format version.
pub const DATA_WAL_VERSION: u16 = 1;

const WAL_FILE_HEADER_LEN: usize = 12;
const WAL_RECORD_HEADER_LEN: usize = 25;
/// Maximum WAL record payload length (leaves headroom for `ReplicateLogBatch` frame overhead
/// so every WAL entry is guaranteed to fit inside a single `MAX_DATA_FRAME_LEN` replication frame).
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

    /// Block until the `sync_token` returned by [`Self::append_enqueue`] is durably persisted.
    fn wait_synced(&self, _sync_token: u64) -> Result<(), DataError> {
        Ok(())
    }

    /// Append a batch of commands atomically and return their assigned 1-based indices.
    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError>;

    /// Append a follower entry replicated from a leader at a specific `(index, term)`.
    ///
    /// Idempotent if `index <= last_index` and the term matches; advances `leader_term` if `term`
    /// is newer. Returns the new `last_index`.
    fn append_replicated(
        &self,
        index: u64,
        term: LeaderTerm,
        payload: &[u8],
    ) -> Result<u64, DataError>;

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
    let crc = record_crc(kind, index, term, payload);
    out.reserve(WAL_RECORD_HEADER_LEN + payload.len());
    out.push(kind);
    out.extend_from_slice(&index.to_le_bytes());
    out.extend_from_slice(&term.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

struct WalState {
    term: LeaderTerm,
    last_index: u64,
    compacted_up_to: u64,
    entries: BTreeMap<u64, DataLogEntry>,
    buffered_file: Option<File>,
    buffered_poisoned: Option<String>,
}

struct GroupCommitQueue {
    pending_bytes: Vec<u8>,
    /// Monotonic sequence incremented on EVERY `enqueue()` (entries, term advances, markers).
    next_sync_seq: u64,
    /// Highest `sync_seq` durably written + `fdatasync`ed to disk.
    synced_seq: u64,
    /// Permanent poison error once `write_all` or `sync_data` fails; never cleared until reopen.
    poisoned_error: Option<String>,
    stop: bool,
    pause_requested: bool,
    paused: bool,
    replacement_file: Option<File>,
}

struct GroupCommitHandle {
    state: Arc<(Mutex<GroupCommitQueue>, Condvar, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl GroupCommitHandle {
    fn spawn(mut file: File) -> Self {
        let shared = Arc::new((
            Mutex::new(GroupCommitQueue {
                pending_bytes: Vec::with_capacity(64 * 1024),
                next_sync_seq: 0,
                synced_seq: 0,
                poisoned_error: None,
                stop: false,
                pause_requested: false,
                paused: false,
                replacement_file: None,
            }),
            Condvar::new(), // commit_cv: wakes committer thread
            Condvar::new(), // synced_cv: wakes waiting writers / compactor
        ));
        let bg = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rvisor-data-wal-gc".into())
            .spawn(move || {
                let mut local_buf = Vec::with_capacity(64 * 1024);
                loop {
                    let (batch_seq, should_stop) = {
                        let mut q = bg.0.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(new_file) = q.replacement_file.take() {
                                file = new_file;
                            }
                            if q.poisoned_error.is_some() {
                                // Permanently poisoned: never write or advance synced_seq again.
                                if q.pause_requested && !q.paused {
                                    q.paused = true;
                                    bg.2.notify_all();
                                }
                                if q.stop {
                                    break (None, true);
                                }
                                q = bg.1.wait(q).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if q.paused && q.pause_requested {
                                // Stay paused until resume() installs the replacement file and
                                // clears pause_requested; never drain pending_bytes while paused.
                                if q.stop {
                                    break (None, true);
                                }
                                q = bg.1.wait(q).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if !q.pending_bytes.is_empty() {
                                local_buf.clear();
                                std::mem::swap(&mut local_buf, &mut q.pending_bytes);
                                let seq = q.next_sync_seq;
                                break (Some(seq), false);
                            }
                            if q.pause_requested {
                                q.paused = true;
                                bg.2.notify_all();
                                q = bg.1.wait(q).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if q.stop {
                                break (None, true);
                            }
                            q = bg.1.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };

                    if should_stop {
                        break;
                    }

                    if let Some(seq) = batch_seq {
                        let res = file.write_all(&local_buf).and_then(|()| file.sync_data());
                        let mut q = bg.0.lock().unwrap_or_else(|e| e.into_inner());
                        match res {
                            Ok(()) => {
                                if seq > q.synced_seq {
                                    q.synced_seq = seq;
                                }
                            }
                            Err(err) => {
                                q.poisoned_error = Some(err.to_string());
                            }
                        }
                        bg.2.notify_all();
                    }
                }
            })
            .expect("spawn data WAL group-commit thread");

        Self {
            state: shared,
            thread: Some(thread),
        }
    }

    /// Enqueue `bytes` and return the monotonic `sync_seq` that `wait_synced` must wait for.
    /// Rejects writes immediately if the committer is poisoned or stopped.
    fn enqueue(&self, bytes: &[u8]) -> Result<u64, DataError> {
        let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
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
        q.pending_bytes.extend_from_slice(bytes);
        q.next_sync_seq += 1;
        let seq = q.next_sync_seq;
        self.state.1.notify_one();
        Ok(seq)
    }

    /// Return the latest enqueued `sync_seq` (for `flush()`).
    fn current_sync_seq(&self) -> Result<u64, DataError> {
        let q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = q.poisoned_error {
            return Err(DataError::Io(format!(
                "WAL group-commit committer poisoned after I/O failure: {err}"
            )));
        }
        Ok(q.next_sync_seq)
    }

    /// Block until `synced_seq >= target_seq`.
    /// Never returns `Ok(())` if stopped or poisoned before `target_seq` is synced!
    fn wait_synced(&self, target_seq: u64) -> Result<(), DataError> {
        let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        while q.synced_seq < target_seq && q.poisoned_error.is_none() && !q.stop {
            q = self.state.2.wait(q).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(ref err) = q.poisoned_error {
            return Err(DataError::Io(format!(
                "WAL group-commit fsync failed: {err}"
            )));
        }
        if q.synced_seq < target_seq {
            return Err(DataError::Draining(
                "WAL group-commit thread stopped before fsync completed".into(),
            ));
        }
        Ok(())
    }

    /// Flush all queued bytes and pause the committer thread while compacting/swapping the file.
    /// Caller MUST hold `LocalWalDataLog::inner` so no concurrent `enqueue` occurs while draining.
    fn pause_and_drain(&self) -> Result<(), DataError> {
        let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = q.poisoned_error {
            return Err(DataError::Io(format!("WAL committer poisoned: {err}")));
        }
        if q.stop {
            return Err(DataError::Draining("WAL committer stopped".into()));
        }
        q.pause_requested = true;
        self.state.1.notify_one();
        while (!q.paused || !q.pending_bytes.is_empty()) && q.poisoned_error.is_none() && !q.stop {
            q = self.state.2.wait(q).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(err) = q.poisoned_error.clone() {
            q.pause_requested = false;
            q.paused = false;
            self.state.1.notify_one();
            return Err(DataError::Io(format!("WAL drain failed: {err}")));
        }
        if q.stop {
            q.pause_requested = false;
            q.paused = false;
            return Err(DataError::Draining(
                "WAL committer stopped during compaction drain".into(),
            ));
        }
        Ok(())
    }

    /// Resume the committer thread, optionally installing a freshly compacted file handle.
    fn resume(&self, new_file: Option<File>) {
        let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = new_file {
            q.replacement_file = Some(f);
        }
        q.pause_requested = false;
        q.paused = false;
        self.state.1.notify_one();
    }
}

impl Drop for GroupCommitHandle {
    fn drop(&mut self) {
        {
            let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            q.pause_requested = false;
            q.paused = false;
            q.stop = true;
            self.state.1.notify_all();
            self.state.2.notify_all();
        }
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
    group_commit: Option<GroupCommitHandle>,
}

impl std::fmt::Debug for LocalWalDataLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("LocalWalDataLog")
            .field("mode", &self.mode)
            .field("term", &guard.term)
            .field("last_index", &guard.last_index)
            .field("retained_entries", &guard.entries.len())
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
        let mut entries = BTreeMap::new();

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&wal_path)?;

        let file_len = file.metadata()?.len();
        if file_len == 0 {
            file.write_all(&encode_wal_file_header())?;
            file.sync_data()?;
            sync_parent_dir(&dir)?;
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
            let mut rec_hdr = [0u8; WAL_RECORD_HEADER_LEN];
            loop {
                match read_exact_or_eof(&mut file, &mut rec_hdr)? {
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
                let mut payload = vec![0u8; payload_len];
                match read_exact_or_eof(&mut file, &mut payload)? {
                    ReadOutcome::Full => {}
                    ReadOutcome::Eof | ReadOutcome::Truncated => break,
                }
                let actual_crc = record_crc(kind, index, rec_term, &payload);
                if actual_crc != expected_crc {
                    // Torn or corrupted tail record; truncate at last valid offset.
                    break;
                }

                valid_offset += (WAL_RECORD_HEADER_LEN + payload_len) as u64;
                if rec_term > term.0 {
                    term = LeaderTerm(rec_term);
                }
                match kind {
                    REC_KIND_ENTRY => {
                        if index > last_index {
                            last_index = index;
                        }
                        entries.insert(
                            index,
                            DataLogEntry {
                                index,
                                term: LeaderTerm(rec_term),
                                payload,
                            },
                        );
                    }
                    REC_KIND_TERM_ADVANCE => {}
                    REC_KIND_COMPACT_MARKER => {
                        if index > last_index {
                            last_index = index;
                        }
                        if payload.len() >= 8 {
                            let c = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                            compacted_up_to = compacted_up_to.max(c);
                            entries.retain(|&idx, _| idx > compacted_up_to);
                        }
                    }
                    _ => break,
                }
            }

            if valid_offset < file_len {
                file.set_len(valid_offset)?;
                file.sync_data()?;
            }
            file.seek(SeekFrom::End(0))?;
        }

        let (buffered_file, group_commit) = match mode {
            DurabilityMode::InMemory => (None, None),
            DurabilityMode::WalBuffered => (Some(file), None),
            DurabilityMode::WalFdatasyncGroupCommit => (None, Some(GroupCommitHandle::spawn(file))),
        };

        Ok(Self {
            mode,
            state_dir: Some(dir),
            wal_path: Some(wal_path),
            inner: Mutex::new(WalState {
                term,
                last_index,
                compacted_up_to,
                entries,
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

fn read_exact_or_eof(file: &mut File, buf: &mut [u8]) -> Result<ReadOutcome, DataError> {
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

fn write_buffered(state: &mut WalState, bytes: &[u8]) -> Result<(), DataError> {
    if let Some(ref err) = state.buffered_poisoned {
        return Err(DataError::Io(format!(
            "WAL buffered writer poisoned: {err}"
        )));
    }
    if let Some(ref mut f) = state.buffered_file
        && let Err(e) = f.write_all(bytes)
    {
        let msg = e.to_string();
        state.buffered_poisoned = Some(msg.clone());
        return Err(DataError::Io(msg));
    }
    Ok(())
}

impl DataLog for LocalWalDataLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        let (idx, sync_seq) = self.append_enqueue(payload)?;
        self.wait_synced(sync_seq)?;
        Ok(idx)
    }

    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        if payload.len() > MAX_WAL_RECORD_PAYLOAD {
            return Err(DataError::InvalidArgument(format!(
                "WAL record payload {} exceeds max {MAX_WAL_RECORD_PAYLOAD}",
                payload.len()
            )));
        }
        let mut encoded = Vec::with_capacity(if self.mode == DurabilityMode::InMemory {
            0
        } else {
            WAL_RECORD_HEADER_LEN + payload.len()
        });
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next_idx = guard.last_index + 1;
        let term = guard.term;
        if self.mode != DurabilityMode::InMemory {
            encode_record_into(&mut encoded, REC_KIND_ENTRY, next_idx, term.0, payload)?;
        }
        write_buffered(&mut guard, &encoded)?;
        let sync_seq = if let Some(ref gc) = self.group_commit {
            gc.enqueue(&encoded)?
        } else {
            0
        };
        guard.last_index = next_idx;
        guard.entries.insert(
            next_idx,
            DataLogEntry {
                index: next_idx,
                term,
                payload: payload.to_vec(),
            },
        );
        Ok((next_idx, sync_seq))
    }

    fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(sync_token)?;
        }
        Ok(())
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        for p in payloads {
            if p.len() > MAX_WAL_RECORD_PAYLOAD {
                return Err(DataError::InvalidArgument(format!(
                    "WAL record payload {} exceeds max {MAX_WAL_RECORD_PAYLOAD}",
                    p.len()
                )));
            }
        }
        let mut encoded = Vec::new();
        let (indices, sync_seq) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let term = guard.term;
            let mut indices = Vec::with_capacity(payloads.len());
            let mut next_idx = guard.last_index;
            if self.mode != DurabilityMode::InMemory {
                let est: usize = payloads
                    .iter()
                    .map(|p| WAL_RECORD_HEADER_LEN + p.len())
                    .sum();
                encoded.reserve(est);
                for p in payloads {
                    next_idx += 1;
                    encode_record_into(&mut encoded, REC_KIND_ENTRY, next_idx, term.0, p)?;
                    indices.push(next_idx);
                }
            } else {
                for _ in payloads {
                    next_idx += 1;
                    indices.push(next_idx);
                }
            }
            write_buffered(&mut guard, &encoded)?;
            let sync_seq = if let Some(ref gc) = self.group_commit {
                gc.enqueue(&encoded)?
            } else {
                0
            };
            guard.last_index = next_idx;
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
            (indices, sync_seq)
        };

        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(sync_seq)?;
        }
        Ok(indices)
    }

    fn append_replicated(
        &self,
        index: u64,
        term: LeaderTerm,
        payload: &[u8],
    ) -> Result<u64, DataError> {
        if payload.len() > MAX_WAL_RECORD_PAYLOAD {
            return Err(DataError::InvalidArgument(format!(
                "WAL record payload {} exceeds max {MAX_WAL_RECORD_PAYLOAD}",
                payload.len()
            )));
        }
        let mut encoded = Vec::new();
        let (result_idx, sync_seq) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if index <= guard.last_index {
                if term.0 > guard.term.0 {
                    let cur_idx = guard.last_index;
                    if self.mode != DurabilityMode::InMemory {
                        encode_record_into(
                            &mut encoded,
                            REC_KIND_TERM_ADVANCE,
                            cur_idx,
                            term.0,
                            &[],
                        )?;
                    }
                    write_buffered(&mut guard, &encoded)?;
                    let sync_seq = if let Some(ref gc) = self.group_commit {
                        gc.enqueue(&encoded)?
                    } else {
                        0
                    };
                    guard.term = term;
                    (cur_idx, sync_seq)
                } else {
                    return Ok(guard.last_index);
                }
            } else {
                if self.mode != DurabilityMode::InMemory {
                    encode_record_into(&mut encoded, REC_KIND_ENTRY, index, term.0, payload)?;
                }
                write_buffered(&mut guard, &encoded)?;
                let sync_seq = if let Some(ref gc) = self.group_commit {
                    gc.enqueue(&encoded)?
                } else {
                    0
                };
                if term.0 > guard.term.0 {
                    guard.term = term;
                }
                guard.last_index = index;
                guard.entries.insert(
                    index,
                    DataLogEntry {
                        index,
                        term,
                        payload: payload.to_vec(),
                    },
                );
                (index, sync_seq)
            }
        };

        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(sync_seq)?;
        }
        Ok(result_idx)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard
            .entries
            .range(from_index..)
            .map(|(_, e)| e.clone())
            .collect())
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).term
    }

    fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        let mut encoded = Vec::new();
        let sync_seq = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if term.0 <= guard.term.0 {
                return Ok(guard.term);
            }
            let idx = guard.last_index;
            if self.mode != DurabilityMode::InMemory {
                encode_record_into(&mut encoded, REC_KIND_TERM_ADVANCE, idx, term.0, &[])?;
            }
            write_buffered(&mut guard, &encoded)?;
            let sync_seq = if let Some(ref gc) = self.group_commit {
                gc.enqueue(&encoded)?
            } else {
                0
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

        let swap_res = (|| -> Result<Option<File>, DataError> {
            let (Some(dir), Some(wal_path)) = (&self.state_dir, &self.wal_path) else {
                return Ok(None);
            };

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
                    let mut marker_buf = Vec::new();
                    encode_record_into(
                        &mut marker_buf,
                        REC_KIND_COMPACT_MARKER,
                        guard.last_index,
                        guard.term.0,
                        &effective.to_le_bytes(),
                    )?;
                    tmp.write_all(&marker_buf)?;

                    let mut rec_buf = Vec::new();
                    for entry in guard.entries.range((effective + 1)..).map(|(_, e)| e) {
                        rec_buf.clear();
                        encode_record_into(
                            &mut rec_buf,
                            REC_KIND_ENTRY,
                            entry.index,
                            entry.term.0,
                            &entry.payload,
                        )?;
                        tmp.write_all(&rec_buf)?;
                    }
                    tmp.sync_all()?;
                }
                fs::rename(&tmp_path, wal_path)?;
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
                Ok(None)
            } else {
                Ok(Some(reopened))
            }
        })();

        match swap_res {
            Ok(new_file) => {
                guard.compacted_up_to = effective;
                guard.entries.retain(|&idx, _| idx > effective);
                if let Some(ref gc) = self.group_commit {
                    gc.resume(new_file);
                }
                Ok(())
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
        let gc = GroupCommitHandle::spawn(ro_file);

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

    #[test]
    fn group_commit_wait_synced_returns_draining_on_stop_before_target() {
        let dir = fresh_dir("stop");
        let path = dir.join("wal.bin");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("open wal");
        let gc = GroupCommitHandle::spawn(file);

        // Manually mark stop without syncing seq 99 -> wait_synced MUST return Err(Draining)!
        {
            let mut q = gc.state.0.lock().unwrap();
            q.stop = true;
            gc.state.1.notify_all();
            gc.state.2.notify_all();
        }
        let err = gc.wait_synced(99).unwrap_err();
        assert!(
            matches!(err, DataError::Draining(_)),
            "expected Draining error when stopped before sync, got {err:?}"
        );

        drop(gc);
        let _ = fs::remove_dir_all(&dir);
    }
}
