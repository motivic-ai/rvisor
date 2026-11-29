//! Dedicated async group-commit WAL and crash-safe atomic snapshot storage for Raft.
//!
//! Layout inside a node's `state_dir`:
//! - `raft.wal`: append-only IEEE CRC-32 framed records (`RVLW` file header, `RREC` record frames).
//! - `raft.snap`: atomic temp + `fsync` + `rename` snapshot (`RVLS` header + CRC-32).
//!
//! The dedicated [`WalWriter`] background thread receives [`PersistRequest`] batches over an
//! `mpsc` channel, coalesces every queued batch via a `try_recv` drain loop into a single
//! `write_all` + single `File::sync_data()` (`fdatasync`), and sends a single coalesced
//! [`PersistAck`] back to the Raft actor thread.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use rvisor_protocol::LeaderTerm;

use crate::raft::core::{
    HardState, PersistAck, PersistRequest, RaftError, RecoveredState, Snapshot,
};
use crate::raft::wire::{ClusterConfig, EntryKind, LogEntry, MAX_RAFT_FRAME_PAYLOAD};
use crate::util::crc32_ieee;

const WAL_FILE_NAME: &str = "raft.wal";
const WAL_TMP_NAME: &str = "raft.wal.tmp";
const SNAP_FILE_NAME: &str = "raft.snap";
const SNAP_TMP_NAME: &str = "raft.snap.tmp";

const WAL_MAGIC: [u8; 4] = *b"RVLW";
const WAL_VERSION: u16 = 1;
const WAL_HEADER_LEN: usize = 16;

const REC_MAGIC: [u8; 4] = *b"RREC";
const REC_PREFIX_LEN: usize = 12; // magic[4] + body_len[4] + crc32[4]

const REC_KIND_HARD_STATE: u8 = 1;
const REC_KIND_ENTRY: u8 = 2;
const REC_KIND_TRUNCATE: u8 = 3;

const SNAP_MAGIC: [u8; 4] = *b"RVLS";
const SNAP_VERSION: u16 = 1;
const SNAP_HEADER_LEN: usize = 24; // magic[4] + ver[2] + res[2] + payload_len[8] + crc32[4] + res[4]

/// Maximum size of a single WAL record body (32 MiB + record metadata headroom).
const MAX_WAL_RECORD_BODY: usize = (MAX_RAFT_FRAME_PAYLOAD as usize) + 64 * 1024;

/// Durability policy enforced for Raft WAL persistence.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum WalDurability {
    /// Replicated in memory across quorum; no disk I/O.
    InMemory,
    /// Written to CRC32-framed WAL via `write_all` (OS page cache); no `fdatasync`.
    WriteOnly,
    /// Written to CRC32-framed WAL and flushed via `File::sync_data()` (`fdatasync`) per group.
    #[default]
    Fdatasync,
}

impl WalDurability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InMemory => "mem",
            Self::WriteOnly => "wal-write",
            Self::Fdatasync => "wal-fdatasync",
        }
    }
}

/// Synchronous file-backed Raft WAL + atomic snapshot store.
///
/// Normally owned exclusively by the dedicated [`WalWriter`] background thread.
pub struct RaftWal {
    dir: PathBuf,
    durability: WalDurability,
    file: File,
    committed_len: u64,
    stage: Vec<u8>,
    bytes_written: Arc<AtomicU64>,
    sync_count: Arc<AtomicU64>,
}

impl RaftWal {
    /// Open or create `raft.wal` + `raft.snap` inside `dir`, verifying every CRC-32,
    /// safely truncating torn tails, rejecting corrupt mid-log frames, and returning
    /// the reconstructed [`RecoveredState`].
    pub fn open_and_recover(
        dir: impl AsRef<Path>,
        durability: WalDurability,
    ) -> Result<(Self, RecoveredState), RaftError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir).map_err(io_err)?;

        // Clean up any leftover temp files from an interrupted snapshot/rotation.
        let snap_tmp = dir.join(SNAP_TMP_NAME);
        if snap_tmp.exists() {
            let _ = fs::remove_file(&snap_tmp);
        }
        let wal_tmp = dir.join(WAL_TMP_NAME);
        if wal_tmp.exists() {
            let _ = fs::remove_file(&wal_tmp);
        }

        let snap_path = dir.join(SNAP_FILE_NAME);
        let snapshot = if snap_path.is_file() {
            let raw = fs::read(&snap_path).map_err(io_err)?;
            Some(decode_snapshot_file(&raw)?)
        } else {
            None
        };
        let snap_index = snapshot.as_ref().map_or(0, |s| s.last_included_index);

        let wal_path = dir.join(WAL_FILE_NAME);
        let (file, committed_len, hard_state, entries) = if wal_path.is_file() {
            recover_existing_wal(&wal_path, snap_index)?
        } else {
            let f = create_fresh_wal(&wal_path)?;
            sync_dir(&dir)?;
            (f, WAL_HEADER_LEN as u64, HardState::default(), Vec::new())
        };

        let wal = Self {
            dir,
            durability,
            file,
            committed_len,
            stage: Vec::with_capacity(1024 * 1024),
            bytes_written: Arc::new(AtomicU64::new(0)),
            sync_count: Arc::new(AtomicU64::new(0)),
        };

        Ok((
            wal,
            RecoveredState {
                hard_state,
                snapshot,
                entries,
            },
        ))
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written.load(Ordering::Relaxed)
    }

    pub fn sync_count(&self) -> u64 {
        self.sync_count.load(Ordering::Relaxed)
    }

    /// Persist a coalesced group of [`PersistRequest`]s in a single `write_all`
    /// plus a single `File::sync_data()` (when [`WalDurability::Fdatasync`]).
    pub fn apply_persist_group(&mut self, batch: &[PersistRequest]) -> Result<(), RaftError> {
        if batch.is_empty() || self.durability == WalDurability::InMemory {
            return Ok(());
        }

        self.stage.clear();
        for req in batch {
            if let Some(snap) = &req.snapshot {
                // Snapshot + WAL rotation supersedes any earlier staged WAL writes in this group.
                self.stage.clear();
                let hs = req.hard_state.unwrap_or_default();
                self.write_snapshot_and_rotate(snap, hs, &req.snapshot_suffix)?;
                continue;
            }
            if let Some(hs) = req.hard_state {
                encode_hard_state_record(&mut self.stage, hs);
            }
            if let Some(keep_up_to) = req.truncate_after {
                encode_truncate_record(&mut self.stage, keep_up_to);
            }
            for entry in &req.entries {
                encode_entry_record(&mut self.stage, entry)?;
            }
        }

        if self.stage.is_empty() {
            return Ok(());
        }

        let write_res = self.file.write_all(&self.stage).and_then(|()| {
            if self.durability == WalDurability::Fdatasync {
                self.file.sync_data()?;
                self.sync_count.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        });

        if let Err(err) = write_res {
            let _ = self.file.set_len(self.committed_len);
            let _ = self.file.seek(SeekFrom::Start(self.committed_len));
            return Err(io_err(err));
        }

        let len = self.stage.len() as u64;
        self.committed_len += len;
        self.bytes_written.fetch_add(len, Ordering::Relaxed);
        Ok(())
    }

    fn write_snapshot_and_rotate(
        &mut self,
        snap: &Snapshot,
        hs: HardState,
        suffix: &[LogEntry],
    ) -> Result<(), RaftError> {
        let snap_bytes = encode_snapshot_file(snap)?;
        let snap_tmp = self.dir.join(SNAP_TMP_NAME);
        let snap_path = self.dir.join(SNAP_FILE_NAME);
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&snap_tmp)
                .map_err(io_err)?;
            f.write_all(&snap_bytes).map_err(io_err)?;
            if self.durability == WalDurability::Fdatasync {
                f.sync_all().map_err(io_err)?;
                self.sync_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        fs::rename(&snap_tmp, &snap_path).map_err(io_err)?;
        if self.durability == WalDurability::Fdatasync {
            sync_dir(&self.dir)?;
        }
        self.bytes_written
            .fetch_add(snap_bytes.len() as u64, Ordering::Relaxed);

        // Atomically rotate `raft.wal` preserving `HardState` and any suffix entries > snapshot_index.
        let mut rotated_buf = Vec::with_capacity(WAL_HEADER_LEN + 64 + suffix.len() * 128);
        rotated_buf.extend_from_slice(&wal_header_bytes());
        encode_hard_state_record(&mut rotated_buf, hs);
        for entry in suffix {
            if entry.index > snap.last_included_index {
                encode_entry_record(&mut rotated_buf, entry)?;
            }
        }

        let wal_tmp = self.dir.join(WAL_TMP_NAME);
        let wal_path = self.dir.join(WAL_FILE_NAME);
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&wal_tmp)
                .map_err(io_err)?;
            f.write_all(&rotated_buf).map_err(io_err)?;
            if self.durability == WalDurability::Fdatasync {
                f.sync_all().map_err(io_err)?;
                self.sync_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        fs::rename(&wal_tmp, &wal_path).map_err(io_err)?;
        if self.durability == WalDurability::Fdatasync {
            sync_dir(&self.dir)?;
        }

        let mut new_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&wal_path)
            .map_err(io_err)?;
        let new_len = new_file.seek(SeekFrom::End(0)).map_err(io_err)?;
        self.file = new_file;
        self.committed_len = new_len;
        self.bytes_written
            .fetch_add(rotated_buf.len() as u64, Ordering::Relaxed);
        Ok(())
    }
}

enum WalCmd {
    Persist(Box<PersistRequest>),
    Shutdown,
}

/// Dedicated background group-commit WAL writer thread.
pub struct WalWriter {
    tx: Option<mpsc::Sender<WalCmd>>,
    abort: Arc<AtomicBool>,
    bytes_written: Arc<AtomicU64>,
    sync_count: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl WalWriter {
    /// Spawn a dedicated group-commit WAL writer thread owning `wal`.
    ///
    /// Every coalesced persist group invokes `on_ack(Ok(PersistAck))` (or `Err`)
    /// so the Raft actor advances `persisted_index` and releases deferred RPCs
    /// strictly after durability is confirmed.
    pub fn spawn<F>(mut wal: RaftWal, on_ack: F) -> Self
    where
        F: Fn(Result<PersistAck, RaftError>) -> bool + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<WalCmd>();
        let abort = Arc::new(AtomicBool::new(false));
        let bytes_written = Arc::clone(&wal.bytes_written);
        let sync_count = Arc::clone(&wal.sync_count);

        let abort_bg = Arc::clone(&abort);
        let handle = thread::spawn(move || {
            let mut batch = Vec::with_capacity(32);
            while !abort_bg.load(Ordering::Acquire) {
                let Ok(first) = rx.recv() else {
                    break;
                };
                if abort_bg.load(Ordering::Acquire) {
                    break;
                }
                batch.clear();
                let mut shutdown = false;
                match first {
                    WalCmd::Persist(req) => batch.push(*req),
                    WalCmd::Shutdown => shutdown = true,
                }
                while !shutdown {
                    match rx.try_recv() {
                        Ok(WalCmd::Persist(req)) => batch.push(*req),
                        Ok(WalCmd::Shutdown) => {
                            shutdown = true;
                            break;
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            shutdown = true;
                            break;
                        }
                    }
                }
                if !batch.is_empty() && !abort_bg.load(Ordering::Acquire) {
                    let last_id = batch.last().unwrap().persist_id;
                    let res = wal.apply_persist_group(&batch).map(|()| PersistAck {
                        persist_id: last_id,
                    });
                    if !on_ack(res) {
                        break;
                    }
                }
                if shutdown {
                    break;
                }
            }
        });

        Self {
            tx: Some(tx),
            abort,
            bytes_written,
            sync_count,
            thread: Some(handle),
        }
    }

    pub fn enqueue(&self, req: PersistRequest) -> Result<(), RaftError> {
        self.tx
            .as_ref()
            .ok_or(RaftError::NodeStopped)?
            .send(WalCmd::Persist(Box::new(req)))
            .map_err(|_| RaftError::NodeStopped)
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written.load(Ordering::Relaxed)
    }

    pub fn sync_count(&self) -> u64 {
        self.sync_count.load(Ordering::Relaxed)
    }

    /// Gracefully flush all queued WAL batches and join the writer thread.
    pub fn shutdown_graceful(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WalCmd::Shutdown);
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }

    /// Immediately abort the WAL writer thread without draining queued batches (crash kill).
    pub fn abort_immediate(&mut self) {
        self.abort.store(true, Ordering::Release);
        self.tx.take();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WalWriter {
    fn drop(&mut self) {
        self.shutdown_graceful();
    }
}

// --- Binary encoding & crash recovery helpers ---

fn io_err(err: std::io::Error) -> RaftError {
    RaftError::Io(err.to_string())
}

fn wal_header_bytes() -> [u8; WAL_HEADER_LEN] {
    let mut hdr = [0u8; WAL_HEADER_LEN];
    hdr[0..4].copy_from_slice(&WAL_MAGIC);
    hdr[4..6].copy_from_slice(&WAL_VERSION.to_le_bytes());
    // hdr[6..16] reserved zero
    hdr
}

fn create_fresh_wal(path: &Path) -> Result<File, RaftError> {
    let mut f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(io_err)?;
    f.write_all(&wal_header_bytes()).map_err(io_err)?;
    f.sync_all().map_err(io_err)?;
    Ok(f)
}

fn push_framed_record(buf: &mut Vec<u8>, body: &[u8]) {
    let crc = crc32_ieee(body);
    buf.extend_from_slice(&REC_MAGIC);
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&crc.to_le_bytes());
    buf.extend_from_slice(body);
}

fn encode_hard_state_record(buf: &mut Vec<u8>, hs: HardState) {
    let mut body = [0u8; 17];
    body[0] = REC_KIND_HARD_STATE;
    body[1..9].copy_from_slice(&hs.term.0.to_le_bytes());
    body[9..17].copy_from_slice(&hs.voted_for.unwrap_or(0).to_le_bytes());
    push_framed_record(buf, &body);
}

fn encode_truncate_record(buf: &mut Vec<u8>, keep_up_to: u64) {
    let mut body = [0u8; 9];
    body[0] = REC_KIND_TRUNCATE;
    body[1..9].copy_from_slice(&keep_up_to.to_le_bytes());
    push_framed_record(buf, &body);
}

fn encode_entry_record(buf: &mut Vec<u8>, entry: &LogEntry) -> Result<(), RaftError> {
    let body_len = 22usize
        .checked_add(entry.payload.len())
        .ok_or_else(|| RaftError::Corruption("WAL entry size overflow".into()))?;
    if body_len > MAX_WAL_RECORD_BODY {
        return Err(RaftError::Corruption(format!(
            "WAL entry body {body_len} exceeds limit {MAX_WAL_RECORD_BODY}"
        )));
    }
    let start_prefix = buf.len();
    buf.resize(start_prefix + REC_PREFIX_LEN, 0);
    let body_start = buf.len();
    buf.push(REC_KIND_ENTRY);
    buf.extend_from_slice(&entry.index.to_le_bytes());
    buf.extend_from_slice(&entry.term.0.to_le_bytes());
    buf.push(entry.kind as u8);
    buf.extend_from_slice(&(entry.payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(&entry.payload);

    let crc = crc32_ieee(&buf[body_start..]);
    buf[start_prefix..start_prefix + 4].copy_from_slice(&REC_MAGIC);
    buf[start_prefix + 4..start_prefix + 8].copy_from_slice(&(body_len as u32).to_le_bytes());
    buf[start_prefix + 8..start_prefix + 12].copy_from_slice(&crc.to_le_bytes());
    Ok(())
}

fn recover_existing_wal(
    path: &Path,
    snap_index: u64,
) -> Result<(File, u64, HardState, Vec<LogEntry>), RaftError> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io_err)?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).map_err(io_err)?;

    if raw.is_empty() {
        file.seek(SeekFrom::Start(0)).map_err(io_err)?;
        file.write_all(&wal_header_bytes()).map_err(io_err)?;
        file.sync_all().map_err(io_err)?;
        return Ok((
            file,
            WAL_HEADER_LEN as u64,
            HardState::default(),
            Vec::new(),
        ));
    }

    if raw.len() < WAL_HEADER_LEN {
        return Err(RaftError::Corruption(format!(
            "raft WAL header truncated: {} bytes",
            raw.len()
        )));
    }
    if raw[0..4] != WAL_MAGIC {
        return Err(RaftError::Corruption(format!(
            "invalid raft WAL magic: {:?}",
            &raw[0..4]
        )));
    }
    let version = u16::from_le_bytes(raw[4..6].try_into().unwrap());
    if version != WAL_VERSION {
        return Err(RaftError::Corruption(format!(
            "unsupported raft WAL version: {version}"
        )));
    }
    if raw[6..16].iter().any(|&b| b != 0) {
        return Err(RaftError::Corruption(
            "non-zero reserved bytes in raft WAL header".into(),
        ));
    }

    let mut hard_state = HardState::default();
    let mut entries: Vec<LogEntry> = Vec::new();
    let mut offset = WAL_HEADER_LEN;
    let mut truncated_tail = false;

    while offset < raw.len() {
        let remaining = raw.len() - offset;
        if remaining < REC_PREFIX_LEN {
            // Torn frame prefix at tail from crash mid-write.
            truncated_tail = true;
            break;
        }
        if raw[offset..offset + 4] != REC_MAGIC {
            // Unflushed zero-filled tail (common on ext4/XFS) -> truncate cleanly.
            if raw[offset..].iter().all(|&b| b == 0) {
                truncated_tail = true;
                break;
            }
            return Err(RaftError::Corruption(format!(
                "corrupt raft WAL record magic at offset {offset}: {:?}",
                &raw[offset..offset + 4]
            )));
        }

        let body_len = u32::from_le_bytes(raw[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let expected_crc = u32::from_le_bytes(raw[offset + 8..offset + 12].try_into().unwrap());

        if body_len == 0 || body_len > MAX_WAL_RECORD_BODY {
            return Err(RaftError::Corruption(format!(
                "invalid raft WAL record body_len {body_len} at offset {offset}"
            )));
        }

        let frame_end = offset
            .checked_add(REC_PREFIX_LEN)
            .and_then(|v| v.checked_add(body_len))
            .ok_or_else(|| RaftError::Corruption("raft WAL offset overflow".into()))?;
        if frame_end > raw.len() {
            // Torn record payload at tail from crash mid-write.
            truncated_tail = true;
            break;
        }

        let body = &raw[offset + REC_PREFIX_LEN..frame_end];
        let actual_crc = crc32_ieee(body);
        if actual_crc != expected_crc {
            return Err(RaftError::Corruption(format!(
                "raft WAL CRC mismatch at offset {offset}: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        match body[0] {
            REC_KIND_HARD_STATE => {
                if body.len() != 17 {
                    return Err(RaftError::Corruption(format!(
                        "invalid HardState WAL body len {}",
                        body.len()
                    )));
                }
                let term = LeaderTerm(u64::from_le_bytes(body[1..9].try_into().unwrap()));
                let voted = u64::from_le_bytes(body[9..17].try_into().unwrap());
                hard_state = HardState {
                    term,
                    voted_for: if voted == 0 { None } else { Some(voted) },
                };
            }
            REC_KIND_TRUNCATE => {
                if body.len() != 9 {
                    return Err(RaftError::Corruption(format!(
                        "invalid Truncate WAL body len {}",
                        body.len()
                    )));
                }
                let keep_up_to = u64::from_le_bytes(body[1..9].try_into().unwrap());
                entries.retain(|e| e.index <= keep_up_to);
            }
            REC_KIND_ENTRY => {
                if body.len() < 22 {
                    return Err(RaftError::Corruption(format!(
                        "truncated Entry WAL body len {}",
                        body.len()
                    )));
                }
                let index = u64::from_le_bytes(body[1..9].try_into().unwrap());
                let term = LeaderTerm(u64::from_le_bytes(body[9..17].try_into().unwrap()));
                let kind = EntryKind::from_u8(body[17])
                    .map_err(|e| RaftError::Corruption(e.to_string()))?;
                let payload_len = u32::from_le_bytes(body[18..22].try_into().unwrap()) as usize;
                if body.len() != 22 + payload_len {
                    return Err(RaftError::Corruption(format!(
                        "Entry WAL payload length mismatch: expected {}, got {}",
                        22 + payload_len,
                        body.len()
                    )));
                }
                if index == 0 {
                    return Err(RaftError::Corruption(
                        "Entry WAL record has invalid index 0".into(),
                    ));
                }
                if index <= snap_index {
                    // Already folded into `raft.snap` (crash between snap rename & WAL rotate).
                    offset = frame_end;
                    continue;
                }
                let expected_idx = entries.last().map_or(snap_index + 1, |prev| prev.index + 1);
                if index != expected_idx {
                    return Err(RaftError::Corruption(format!(
                        "non-contiguous raft WAL entry index: expected {expected_idx}, got {index}"
                    )));
                }
                entries.push(LogEntry {
                    index,
                    term,
                    kind,
                    payload: body[22..].to_vec(),
                });
            }
            other => {
                return Err(RaftError::Corruption(format!(
                    "unknown raft WAL record kind {other} at offset {offset}"
                )));
            }
        }

        offset = frame_end;
    }

    let valid_len = offset as u64;
    if truncated_tail {
        file.set_len(valid_len).map_err(io_err)?;
        file.sync_all().map_err(io_err)?;
    }
    file.seek(SeekFrom::Start(valid_len)).map_err(io_err)?;
    Ok((file, valid_len, hard_state, entries))
}

fn encode_snapshot_file(snap: &Snapshot) -> Result<Vec<u8>, RaftError> {
    let cfg_bytes = snap.config.encode();
    let cfg_len = u32::try_from(cfg_bytes.len())
        .map_err(|_| RaftError::Snapshot("snapshot config too large".into()))?;
    let data_len = u32::try_from(snap.data.len())
        .map_err(|_| RaftError::Snapshot("snapshot data too large".into()))?;
    let payload_len = 24usize + cfg_bytes.len() + snap.data.len();

    let mut out = Vec::with_capacity(SNAP_HEADER_LEN + payload_len);
    out.resize(SNAP_HEADER_LEN, 0);
    out.extend_from_slice(&snap.last_included_index.to_le_bytes());
    out.extend_from_slice(&snap.last_included_term.0.to_le_bytes());
    out.extend_from_slice(&cfg_len.to_le_bytes());
    out.extend_from_slice(&cfg_bytes);
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&snap.data);

    let crc = crc32_ieee(&out[SNAP_HEADER_LEN..]);
    out[0..4].copy_from_slice(&SNAP_MAGIC);
    out[4..6].copy_from_slice(&SNAP_VERSION.to_le_bytes());
    // out[6..8] reserved zero
    out[8..16].copy_from_slice(&(payload_len as u64).to_le_bytes());
    out[16..20].copy_from_slice(&crc.to_le_bytes());
    // out[20..24] reserved zero
    Ok(out)
}

fn decode_snapshot_file(raw: &[u8]) -> Result<Snapshot, RaftError> {
    if raw.len() < SNAP_HEADER_LEN {
        return Err(RaftError::Corruption(format!(
            "raft snapshot header truncated: {} bytes",
            raw.len()
        )));
    }
    if raw[0..4] != SNAP_MAGIC {
        return Err(RaftError::Corruption(format!(
            "invalid raft snapshot magic: {:?}",
            &raw[0..4]
        )));
    }
    let version = u16::from_le_bytes(raw[4..6].try_into().unwrap());
    if version != SNAP_VERSION {
        return Err(RaftError::Corruption(format!(
            "unsupported raft snapshot version: {version}"
        )));
    }
    if raw[6..8] != [0, 0] || raw[20..24] != [0, 0, 0, 0] {
        return Err(RaftError::Corruption(
            "non-zero reserved bytes in raft snapshot header".into(),
        ));
    }
    let payload_len_u64 = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let payload_len = usize::try_from(payload_len_u64)
        .map_err(|_| RaftError::Corruption("raft snapshot payload_len overflow".into()))?;
    let expected_crc = u32::from_le_bytes(raw[16..20].try_into().unwrap());

    let expected_total = SNAP_HEADER_LEN
        .checked_add(payload_len)
        .ok_or_else(|| RaftError::Corruption("raft snapshot total length overflow".into()))?;
    if raw.len() != expected_total {
        return Err(RaftError::Corruption(format!(
            "raft snapshot length mismatch: expected {expected_total}, got {}",
            raw.len()
        )));
    }

    let payload = &raw[SNAP_HEADER_LEN..];
    let actual_crc = crc32_ieee(payload);
    if actual_crc != expected_crc {
        return Err(RaftError::Corruption(format!(
            "raft snapshot CRC mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
        )));
    }

    if payload.len() < 24 {
        return Err(RaftError::Corruption(
            "raft snapshot payload too short".into(),
        ));
    }
    let last_included_index = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let last_included_term = LeaderTerm(u64::from_le_bytes(payload[8..16].try_into().unwrap()));
    let cfg_len = u32::from_le_bytes(payload[16..20].try_into().unwrap()) as usize;
    let cfg_end = 20usize
        .checked_add(cfg_len)
        .ok_or_else(|| RaftError::Corruption("snapshot cfg_len overflow".into()))?;
    if cfg_end + 4 > payload.len() {
        return Err(RaftError::Corruption(
            "raft snapshot config truncated".into(),
        ));
    }
    let config = ClusterConfig::decode(&payload[20..cfg_end])
        .map_err(|e| RaftError::Corruption(e.to_string()))?;
    let data_len = u32::from_le_bytes(payload[cfg_end..cfg_end + 4].try_into().unwrap()) as usize;
    let data_start = cfg_end + 4;
    let data_end = data_start
        .checked_add(data_len)
        .ok_or_else(|| RaftError::Corruption("snapshot data_len overflow".into()))?;
    if data_end != payload.len() {
        return Err(RaftError::Corruption(format!(
            "raft snapshot data length mismatch: expected {data_end}, got {}",
            payload.len()
        )));
    }

    Ok(Snapshot {
        last_included_index,
        last_included_term,
        config,
        data: payload[data_start..data_end].to_vec(),
    })
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), RaftError> {
    let f = File::open(dir).map_err(io_err)?;
    f.sync_all().map_err(io_err)?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<(), RaftError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-raft-wal-{label}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_entry(index: u64, term: u64, data: &[u8]) -> LogEntry {
        LogEntry {
            index,
            term: LeaderTerm(term),
            kind: EntryKind::Normal,
            payload: data.to_vec(),
        }
    }

    #[test]
    fn wal_recovers_hard_state_entries_truncation_and_torn_tail() {
        let dir = TempDir::new("recover");
        {
            let (mut wal, rec) =
                RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
            assert_eq!(rec.hard_state, HardState::default());
            assert!(rec.entries.is_empty());

            wal.apply_persist_group(&[
                PersistRequest {
                    persist_id: 1,
                    hard_state: Some(HardState {
                        term: LeaderTerm(2),
                        voted_for: Some(1),
                    }),
                    truncate_after: None,
                    entries: vec![
                        make_entry(1, 1, b"a"),
                        make_entry(2, 1, b"b"),
                        make_entry(3, 1, b"c"),
                    ],
                    snapshot: None,
                    snapshot_suffix: Vec::new(),
                },
                PersistRequest {
                    persist_id: 2,
                    hard_state: Some(HardState {
                        term: LeaderTerm(3),
                        voted_for: Some(2),
                    }),
                    truncate_after: Some(1),
                    entries: vec![make_entry(2, 3, b"b2"), make_entry(3, 3, b"c2")],
                    snapshot: None,
                    snapshot_suffix: Vec::new(),
                },
            ])
            .unwrap();
            assert_eq!(
                wal.sync_count(),
                1,
                "group commit must coalesce into 1 sync"
            );
        }

        // Append a torn partial record tail to simulate crash mid-write.
        let wal_path = dir.0.join(WAL_FILE_NAME);
        let valid_len = fs::metadata(&wal_path).unwrap().len();
        {
            let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
            f.write_all(&REC_MAGIC).unwrap();
            f.write_all(&100u32.to_le_bytes()).unwrap();
            f.write_all(&0xDEAD_BEEFu32.to_le_bytes()).unwrap();
            f.write_all(&[1, 2, 3, 4]).unwrap(); // short of 100 bytes
        }

        let (_, rec) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
        assert_eq!(
            rec.hard_state,
            HardState {
                term: LeaderTerm(3),
                voted_for: Some(2),
            }
        );
        assert_eq!(
            rec.entries,
            vec![
                make_entry(1, 1, b"a"),
                make_entry(2, 3, b"b2"),
                make_entry(3, 3, b"c2"),
            ]
        );
        assert_eq!(
            fs::metadata(&wal_path).unwrap().len(),
            valid_len,
            "torn tail must be truncated cleanly"
        );
    }

    #[test]
    fn wal_rejects_corrupt_mid_log_frame() {
        let dir = TempDir::new("corrupt");
        {
            let (mut wal, _) = RaftWal::open_and_recover(&dir.0, WalDurability::WriteOnly).unwrap();
            wal.apply_persist_group(&[PersistRequest {
                persist_id: 1,
                hard_state: None,
                truncate_after: None,
                entries: vec![make_entry(1, 1, b"hello"), make_entry(2, 1, b"world")],
                snapshot: None,
                snapshot_suffix: Vec::new(),
            }])
            .unwrap();
        }
        let wal_path = dir.0.join(WAL_FILE_NAME);
        let mut bytes = fs::read(&wal_path).unwrap();
        // Flip a payload byte in the first record.
        let pos = WAL_HEADER_LEN + REC_PREFIX_LEN + 22;
        bytes[pos] ^= 0xFF;
        fs::write(&wal_path, &bytes).unwrap();

        let err = RaftWal::open_and_recover(&dir.0, WalDurability::WriteOnly)
            .err()
            .expect("must reject CRC corruption");
        assert!(matches!(err, RaftError::Corruption(_)));
    }

    #[test]
    fn wal_snapshot_rotation_and_recovery_preserves_suffix() {
        let dir = TempDir::new("snap");
        let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);
        let snap = Snapshot {
            last_included_index: 2,
            last_included_term: LeaderTerm(4),
            config: cfg,
            data: b"snap-state-at-2".to_vec(),
        };
        {
            let (mut wal, _) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
            wal.apply_persist_group(&[PersistRequest {
                persist_id: 1,
                hard_state: Some(HardState {
                    term: LeaderTerm(4),
                    voted_for: Some(1),
                }),
                truncate_after: None,
                entries: Vec::new(),
                snapshot: Some(snap.clone()),
                snapshot_suffix: vec![make_entry(3, 4, b"after-snap")],
            }])
            .unwrap();
        }
        let (_, rec) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
        assert_eq!(rec.snapshot, Some(snap));
        assert_eq!(rec.hard_state.term, LeaderTerm(4));
        assert_eq!(rec.hard_state.voted_for, Some(1));
        assert_eq!(rec.entries, vec![make_entry(3, 4, b"after-snap")]);
    }
}
