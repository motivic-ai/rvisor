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
const MAX_WAL_RECORD_PAYLOAD: usize = 32 * 1024 * 1024;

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
}

struct GroupCommitQueue {
    pending_bytes: Vec<u8>,
    pending_max_index: u64,
    synced_index: u64,
    last_error: Option<String>,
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
    fn spawn(mut file: File, initial_index: u64) -> Self {
        let shared = Arc::new((
            Mutex::new(GroupCommitQueue {
                pending_bytes: Vec::with_capacity(64 * 1024),
                pending_max_index: initial_index,
                synced_index: initial_index,
                last_error: None,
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
                    let (target_idx, should_stop) = {
                        let mut q = bg.0.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(new_file) = q.replacement_file.take() {
                                file = new_file;
                            }
                            if q.pause_requested && q.pending_bytes.is_empty() {
                                q.paused = true;
                                bg.2.notify_all();
                                q = bg.1.wait(q).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if !q.pending_bytes.is_empty() {
                                local_buf.clear();
                                std::mem::swap(&mut local_buf, &mut q.pending_bytes);
                                let max_idx = q.pending_max_index;
                                break (Some(max_idx), false);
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

                    if let Some(max_idx) = target_idx {
                        let res = file.write_all(&local_buf).and_then(|()| file.sync_data());
                        let mut q = bg.0.lock().unwrap_or_else(|e| e.into_inner());
                        match res {
                            Ok(()) => {
                                if max_idx > q.synced_index {
                                    q.synced_index = max_idx;
                                }
                                q.last_error = None;
                            }
                            Err(err) => {
                                q.last_error = Some(err.to_string());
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

    /// Enqueue `bytes` representing records up to `target_index` without waiting yet.
    fn enqueue(&self, bytes: &[u8], target_index: u64) {
        let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        q.pending_bytes.extend_from_slice(bytes);
        if target_index > q.pending_max_index {
            q.pending_max_index = target_index;
        }
        self.state.1.notify_one();
    }

    /// Block until `synced_index >= target_index`.
    fn wait_synced(&self, target_index: u64) -> Result<(), DataError> {
        let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        while q.synced_index < target_index && q.last_error.is_none() && !q.stop {
            q = self.state.2.wait(q).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(ref err) = q.last_error {
            return Err(DataError::Io(format!(
                "WAL group-commit fsync failed: {err}"
            )));
        }
        Ok(())
    }

    /// Flush all queued bytes and pause the committer thread while compacting/swapping the file.
    fn pause_and_drain(&self) -> Result<(), DataError> {
        let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        q.pause_requested = true;
        self.state.1.notify_one();
        while (!q.paused || !q.pending_bytes.is_empty()) && q.last_error.is_none() && !q.stop {
            q = self.state.2.wait(q).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(err) = q.last_error.clone() {
            q.pause_requested = false;
            q.paused = false;
            self.state.1.notify_one();
            return Err(DataError::Io(format!("WAL drain failed: {err}")));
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
            q.stop = true;
            self.state.1.notify_all();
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

                if payload_len > MAX_WAL_RECORD_PAYLOAD {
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
            DurabilityMode::WalFdatasyncGroupCommit => {
                (None, Some(GroupCommitHandle::spawn(file, last_index)))
            }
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

impl DataLog for LocalWalDataLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        let mut encoded = Vec::with_capacity(WAL_RECORD_HEADER_LEN + payload.len());
        let target_index = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let next_idx = guard.last_index + 1;
            let term = guard.term;
            if self.mode != DurabilityMode::InMemory {
                encode_record_into(&mut encoded, REC_KIND_ENTRY, next_idx, term.0, payload)?;
            }
            if let Some(ref mut f) = guard.buffered_file {
                f.write_all(&encoded)?;
            }
            guard.last_index = next_idx;
            guard.entries.insert(
                next_idx,
                DataLogEntry {
                    index: next_idx,
                    term,
                    payload: payload.to_vec(),
                },
            );
            if let Some(ref gc) = self.group_commit {
                gc.enqueue(&encoded, next_idx);
            }
            next_idx
        };

        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(target_index)?;
        }
        Ok(target_index)
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        let mut encoded = Vec::new();
        let (indices, target_index) = {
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
            if let Some(ref mut f) = guard.buffered_file {
                f.write_all(&encoded)?;
            }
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
            if let Some(ref gc) = self.group_commit {
                gc.enqueue(&encoded, next_idx);
            }
            (indices, next_idx)
        };

        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(target_index)?;
        }
        Ok(indices)
    }

    fn append_replicated(
        &self,
        index: u64,
        term: LeaderTerm,
        payload: &[u8],
    ) -> Result<u64, DataError> {
        let mut encoded = Vec::new();
        let wait_idx = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if term.0 > guard.term.0 {
                guard.term = term;
            }
            if index <= guard.last_index {
                return Ok(guard.last_index);
            }
            if self.mode != DurabilityMode::InMemory {
                encode_record_into(&mut encoded, REC_KIND_ENTRY, index, term.0, payload)?;
            }
            if let Some(ref mut f) = guard.buffered_file {
                f.write_all(&encoded)?;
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
            if let Some(ref gc) = self.group_commit {
                gc.enqueue(&encoded, index);
            }
            index
        };

        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(wait_idx)?;
        }
        Ok(wait_idx)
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
        let wait_idx = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if term.0 <= guard.term.0 {
                return Ok(guard.term);
            }
            guard.term = term;
            let idx = guard.last_index;
            if self.mode != DurabilityMode::InMemory {
                encode_record_into(&mut encoded, REC_KIND_TERM_ADVANCE, idx, term.0, &[])?;
            }
            if let Some(ref mut f) = guard.buffered_file {
                f.write_all(&encoded)?;
            }
            if let Some(ref gc) = self.group_commit {
                gc.enqueue(&encoded, idx);
            }
            idx
        };

        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(wait_idx)?;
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

        if let Some(ref gc) = self.group_commit {
            gc.pause_and_drain()?;
        }

        let res = (|| -> Result<Option<File>, DataError> {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let effective = up_to_index.min(guard.last_index);
            if effective <= guard.compacted_up_to {
                return Ok(None);
            }
            guard.compacted_up_to = effective;
            guard.entries.retain(|&idx, _| idx > effective);

            let (Some(dir), Some(wal_path)) = (&self.state_dir, &self.wal_path) else {
                return Ok(None);
            };

            let seq = COMPACT_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = dir.join(format!(".data.wal.compact.{}.{seq}", std::process::id()));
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
                    &guard.compacted_up_to.to_le_bytes(),
                )?;
                tmp.write_all(&marker_buf)?;

                let mut rec_buf = Vec::new();
                for entry in guard.entries.values() {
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
            let mut reopened = OpenOptions::new().read(true).write(true).open(wal_path)?;
            reopened.seek(SeekFrom::End(0))?;
            if self.mode == DurabilityMode::WalBuffered {
                guard.buffered_file = Some(reopened);
                Ok(None)
            } else {
                Ok(Some(reopened))
            }
        })();

        match res {
            Ok(new_file) => {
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
        let last = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut f) = guard.buffered_file {
                f.flush()?;
                f.sync_data()?;
            }
            guard.last_index
        };
        if let Some(ref gc) = self.group_commit {
            gc.wait_synced(last)?;
        }
        Ok(())
    }
}
