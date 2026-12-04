use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_protocol::LeaderTerm;

use super::codec::{
    ReadOutcome, encode_record_header_parts, encode_record_into, encode_wal_file_header,
    read_disk_entries_from, read_exact_or_eof, record_crc, sync_parent_dir,
    write_all_vectored_pair,
};
use super::group_commit::GroupCommitHandle;
use super::{
    BatchEnqueueError, CommitStats, DATA_WAL_MAGIC, DATA_WAL_VERSION, DataLog, DataLogEntry,
    DurabilityMode, MAX_WAL_RECORD_PAYLOAD, REC_KIND_COMPACT_MARKER, REC_KIND_ENTRY,
    REC_KIND_TERM_ADVANCE, WAL_FILE_HEADER_LEN, WAL_RECORD_HEADER_LEN, nanos,
};
use crate::error::DataError;

const STACK_WAL_WRITE_SMALL: usize = 512;
const STACK_WAL_WRITE_MAX: usize = 4096;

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
