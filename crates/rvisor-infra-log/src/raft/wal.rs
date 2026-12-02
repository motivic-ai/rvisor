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
use crate::raft::wire::{
    ClusterConfig, EntryKind, LogEntry, MAX_RAFT_FRAME_PAYLOAD, MAX_TOTAL_SNAPSHOT_BYTES,
};
use crate::util::{crc32_ieee, crc32_update};

const WAL_FILE_NAME: &str = "raft.wal";
const WAL_TMP_NAME: &str = "raft.wal.tmp";
const SNAP_FILE_NAME: &str = "raft.snap";
const SNAP_TMP_NAME: &str = "raft.snap.tmp";

const WAL_MAGIC: [u8; 4] = *b"RVLW";
const WAL_VERSION: u16 = 3;
/// Fixed 24-byte WAL file header:
/// `magic[4] + version[2] + reserved[2] + base_index[8] + base_term[8]`.
const WAL_HEADER_LEN: usize = 24;

const REC_MAGIC: [u8; 4] = *b"RREC";
const REC_PREFIX_LEN: usize = 12; // magic[4] + body_len[4] + crc32[4]

const REC_KIND_HARD_STATE: u8 = 1;
const REC_KIND_ENTRY: u8 = 2;
const REC_KIND_TRUNCATE: u8 = 3;

const SNAP_MAGIC: [u8; 4] = *b"RVLS";
const SNAP_VERSION: u16 = 3;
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

        // Clean up any leftover temp files from an interrupted snapshot/rotation
        // (both legacy `raft.snap.tmp` and async `raft.snap.<index>.<term>.<seq>.tmp`).
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if name_str == WAL_TMP_NAME
                    || name_str == SNAP_TMP_NAME
                    || (name_str.starts_with("raft.snap.") && name_str.ends_with(".tmp"))
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }

        let snap_path = dir.join(SNAP_FILE_NAME);
        let snap_with_hs = if snap_path.is_file() {
            Some(read_snapshot_file(&snap_path)?)
        } else {
            None
        };
        let (snapshot, snap_hs) = match snap_with_hs {
            Some((s, hs)) => (Some(s), hs),
            None => (None, HardState::default()),
        };

        let wal_path = dir.join(WAL_FILE_NAME);
        let (mut file, mut committed_len, wal_hs, entries, needs_wal_rotation) =
            if wal_path.is_file() {
                recover_existing_wal(&wal_path, snapshot.as_ref())?
            } else {
                let (base_idx, base_term) = snapshot.as_ref().map_or((0, LeaderTerm(0)), |s| {
                    (s.last_included_index, s.last_included_term)
                });
                let f = create_fresh_wal(&wal_path, base_idx, base_term)?;
                sync_dir(&dir)?;
                (
                    f,
                    WAL_HEADER_LEN as u64,
                    HardState::default(),
                    Vec::new(),
                    false,
                )
            };

        let mut hard_state = merge_hard_state(wal_hs, snap_hs)?;
        if let Some(ref snap) = snapshot
            && hard_state.term < snap.last_included_term
        {
            hard_state = HardState {
                term: snap.last_included_term,
                voted_for: None,
            };
        }

        // If a prior crash happened between `raft.snap` rename and `raft.wal` rotation,
        // complete the interrupted atomic WAL rotation now so subsequent appends start
        // from a clean `(snap.last_included_index, snap.last_included_term)` base.
        if needs_wal_rotation && let Some(ref snap) = snapshot {
            drop(file);
            let (rotated_file, rotated_len) =
                rotate_wal_file(&dir, durability, snap, hard_state, &entries)?;
            file = rotated_file;
            committed_len = rotated_len;
        }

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
                let hs = req.hard_state.ok_or_else(|| {
                    RaftError::Corruption("snapshot persist request missing HardState".into())
                })?;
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
        let effective_hs = effective_snapshot_hard_state(snap, hs);
        let snap_tmp = self.dir.join(SNAP_TMP_NAME);
        let snap_path = self.dir.join(SNAP_FILE_NAME);
        let total_snap_bytes =
            write_snapshot_streaming_to_path(&snap_tmp, self.durability, snap, effective_hs)?;
        if self.durability == WalDurability::Fdatasync {
            self.sync_count.fetch_add(1, Ordering::Relaxed);
        }
        fs::rename(&snap_tmp, &snap_path).map_err(io_err)?;
        if self.durability == WalDurability::Fdatasync {
            sync_dir(&self.dir)?;
        }
        self.bytes_written
            .fetch_add(total_snap_bytes, Ordering::Relaxed);

        let (new_file, new_len) =
            rotate_wal_file(&self.dir, self.durability, snap, effective_hs, suffix)?;
        if self.durability == WalDurability::Fdatasync {
            self.sync_count.fetch_add(1, Ordering::Relaxed);
        }
        self.file = new_file;
        self.committed_len = new_len;
        self.bytes_written.fetch_add(new_len, Ordering::Relaxed);
        Ok(())
    }

    fn install_prewritten_snapshot_and_rotate(
        &mut self,
        snap: &Snapshot,
        hs: HardState,
        suffix: &[LogEntry],
        tmp_file: &mut TempSnapshotFile,
        snap_bytes_written: u64,
    ) -> Result<(), RaftError> {
        let effective_hs = effective_snapshot_hard_state(snap, hs);
        let tmp_path = tmp_file.path().ok_or_else(|| {
            RaftError::Snapshot("pre-written snapshot temp file already consumed".into())
        })?;
        let snap_path = self.dir.join(SNAP_FILE_NAME);
        fs::rename(tmp_path, &snap_path).map_err(io_err)?;
        tmp_file.disarm();
        if self.durability == WalDurability::Fdatasync {
            sync_dir(&self.dir)?;
            self.sync_count.fetch_add(1, Ordering::Relaxed);
        }
        self.bytes_written
            .fetch_add(snap_bytes_written, Ordering::Relaxed);

        let (new_file, new_len) =
            rotate_wal_file(&self.dir, self.durability, snap, effective_hs, suffix)?;
        if self.durability == WalDurability::Fdatasync {
            self.sync_count.fetch_add(1, Ordering::Relaxed);
        }
        self.file = new_file;
        self.committed_len = new_len;
        self.bytes_written.fetch_add(new_len, Ordering::Relaxed);
        Ok(())
    }

    fn apply_writer_batch(&mut self, batch: &mut [WalBatchItem]) -> Result<(), RaftError> {
        if batch.is_empty() || self.durability == WalDurability::InMemory {
            return Ok(());
        }

        self.stage.clear();
        for item in batch.iter_mut() {
            match item {
                WalBatchItem::Persist(req) => {
                    if let Some(snap) = &req.snapshot {
                        self.stage.clear();
                        let hs = req.hard_state.ok_or_else(|| {
                            RaftError::Corruption(
                                "snapshot persist request missing HardState".into(),
                            )
                        })?;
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
                WalBatchItem::PrewrittenSnapshot {
                    req,
                    tmp_file,
                    snap_bytes_written,
                } => {
                    self.stage.clear();
                    let snap = req.snapshot.as_ref().ok_or_else(|| {
                        RaftError::Corruption(
                            "pre-written snapshot persist request missing Snapshot".into(),
                        )
                    })?;
                    let hs = req.hard_state.ok_or_else(|| {
                        RaftError::Corruption("snapshot persist request missing HardState".into())
                    })?;
                    self.install_prewritten_snapshot_and_rotate(
                        snap,
                        hs,
                        &req.snapshot_suffix,
                        tmp_file,
                        *snap_bytes_written,
                    )?;
                }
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
}

/// RAII guard for a pre-written `raft.snap.<index>.<term>.<seq>.tmp` file.
///
/// Automatically removes the temporary file on drop unless disarmed after an atomic
/// `fs::rename` into `raft.snap`, preventing temp-file leaks on staleness, errors, or shutdown.
pub(crate) struct TempSnapshotFile {
    path: Option<PathBuf>,
}

impl TempSnapshotFile {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub(crate) fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempSnapshotFile {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Unique temporary snapshot path for off-loop snapshot encoding & persistence.
pub(crate) fn async_snapshot_tmp_path(
    dir: &Path,
    index: u64,
    term: LeaderTerm,
    seq: u64,
) -> PathBuf {
    dir.join(format!("raft.snap.{index}.{}.{seq}.tmp", term.0))
}

#[inline]
fn effective_snapshot_hard_state(snap: &Snapshot, hs: HardState) -> HardState {
    if hs.term < snap.last_included_term {
        HardState {
            term: snap.last_included_term,
            voted_for: None,
        }
    } else {
        hs
    }
}

/// Stream-write a full `RVLS` v3 snapshot file (header + metadata + payload, with incremental
/// IEEE CRC-32 and optional `sync_all`) directly to `tmp_path`, without allocating a second
/// copy of `snap.data`. Safe to call from a dedicated background snapshot thread.
pub(crate) fn write_snapshot_streaming_to_path(
    tmp_path: &Path,
    durability: WalDurability,
    snap: &Snapshot,
    hs: HardState,
) -> Result<u64, RaftError> {
    let effective_hs = effective_snapshot_hard_state(snap, hs);
    let (snap_header, meta_prefix, total_snap_bytes) =
        prepare_snapshot_file_headers(snap, effective_hs)?;
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(tmp_path)
        .map_err(io_err)?;
    f.write_all(&snap_header).map_err(io_err)?;
    f.write_all(&meta_prefix).map_err(io_err)?;
    f.write_all(&snap.data).map_err(io_err)?;
    if durability == WalDurability::Fdatasync {
        f.sync_all().map_err(io_err)?;
    }
    Ok(total_snap_bytes)
}

enum WalBatchItem {
    Persist(PersistRequest),
    PrewrittenSnapshot {
        req: PersistRequest,
        tmp_file: TempSnapshotFile,
        snap_bytes_written: u64,
    },
}

impl WalBatchItem {
    fn persist_id(&self) -> u64 {
        match self {
            Self::Persist(req) | Self::PrewrittenSnapshot { req, .. } => req.persist_id,
        }
    }
}

enum WalCmd {
    Persist(Box<PersistRequest>),
    InstallPrewrittenSnapshot {
        req: Box<PersistRequest>,
        tmp_file: TempSnapshotFile,
        snap_bytes_written: u64,
    },
    Shutdown,
}

/// Dedicated background group-commit WAL writer thread.
pub struct WalWriter {
    tx: Option<mpsc::Sender<WalCmd>>,
    abort: Arc<AtomicBool>,
    poisoned: Arc<AtomicBool>,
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
    ///
    /// On any `apply_persist_group` failure, the writer immediately poisons itself
    /// and terminates without persisting any subsequent queued batch.
    pub fn spawn<F>(mut wal: RaftWal, on_ack: F) -> Self
    where
        F: Fn(Result<PersistAck, RaftError>) -> bool + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<WalCmd>();
        let abort = Arc::new(AtomicBool::new(false));
        let poisoned = Arc::new(AtomicBool::new(false));
        let bytes_written = Arc::clone(&wal.bytes_written);
        let sync_count = Arc::clone(&wal.sync_count);

        let abort_bg = Arc::clone(&abort);
        let poisoned_bg = Arc::clone(&poisoned);
        let handle = thread::spawn(move || {
            let mut batch: Vec<WalBatchItem> = Vec::with_capacity(32);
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
                    WalCmd::Persist(req) => batch.push(WalBatchItem::Persist(*req)),
                    WalCmd::InstallPrewrittenSnapshot {
                        req,
                        tmp_file,
                        snap_bytes_written,
                    } => batch.push(WalBatchItem::PrewrittenSnapshot {
                        req: *req,
                        tmp_file,
                        snap_bytes_written,
                    }),
                    WalCmd::Shutdown => shutdown = true,
                }
                while !shutdown {
                    match rx.try_recv() {
                        Ok(WalCmd::Persist(req)) => batch.push(WalBatchItem::Persist(*req)),
                        Ok(WalCmd::InstallPrewrittenSnapshot {
                            req,
                            tmp_file,
                            snap_bytes_written,
                        }) => batch.push(WalBatchItem::PrewrittenSnapshot {
                            req: *req,
                            tmp_file,
                            snap_bytes_written,
                        }),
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
                    let last_id = batch.last().unwrap().persist_id();
                    let res = wal.apply_writer_batch(&mut batch).map(|()| PersistAck {
                        persist_id: last_id,
                    });
                    let failed = res.is_err();
                    let keep_going = on_ack(res);
                    if failed {
                        poisoned_bg.store(true, Ordering::Release);
                        abort_bg.store(true, Ordering::Release);
                        break;
                    }
                    if !keep_going {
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
            poisoned,
            bytes_written,
            sync_count,
            thread: Some(handle),
        }
    }

    pub fn enqueue(&self, req: PersistRequest) -> Result<(), RaftError> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(RaftError::Io(
                "WAL writer halted after persistence error".into(),
            ));
        }
        self.tx
            .as_ref()
            .ok_or(RaftError::NodeStopped)?
            .send(WalCmd::Persist(Box::new(req)))
            .map_err(|_| {
                if self.poisoned.load(Ordering::Acquire) {
                    RaftError::Io("WAL writer halted after persistence error".into())
                } else {
                    RaftError::NodeStopped
                }
            })
    }

    pub(crate) fn enqueue_prewritten_snapshot(
        &self,
        req: PersistRequest,
        tmp_file: TempSnapshotFile,
        snap_bytes_written: u64,
    ) -> Result<(), RaftError> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(RaftError::Io(
                "WAL writer halted after persistence error".into(),
            ));
        }
        self.tx
            .as_ref()
            .ok_or(RaftError::NodeStopped)?
            .send(WalCmd::InstallPrewrittenSnapshot {
                req: Box::new(req),
                tmp_file,
                snap_bytes_written,
            })
            .map_err(|_| {
                if self.poisoned.load(Ordering::Acquire) {
                    RaftError::Io("WAL writer halted after persistence error".into())
                } else {
                    RaftError::NodeStopped
                }
            })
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

fn wal_header_bytes(base_index: u64, base_term: LeaderTerm) -> [u8; WAL_HEADER_LEN] {
    let mut hdr = [0u8; WAL_HEADER_LEN];
    hdr[0..4].copy_from_slice(&WAL_MAGIC);
    hdr[4..6].copy_from_slice(&WAL_VERSION.to_le_bytes());
    // hdr[6..8] reserved zero
    hdr[8..16].copy_from_slice(&base_index.to_le_bytes());
    hdr[16..24].copy_from_slice(&base_term.0.to_le_bytes());
    hdr
}

fn create_fresh_wal(
    path: &Path,
    base_index: u64,
    base_term: LeaderTerm,
) -> Result<File, RaftError> {
    let mut f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(io_err)?;
    f.write_all(&wal_header_bytes(base_index, base_term))
        .map_err(io_err)?;
    f.sync_all().map_err(io_err)?;
    Ok(f)
}

fn rotate_wal_file(
    dir: &Path,
    durability: WalDurability,
    snap: &Snapshot,
    hs: HardState,
    suffix: &[LogEntry],
) -> Result<(File, u64), RaftError> {
    let mut rotated_buf = Vec::with_capacity(WAL_HEADER_LEN + 64 + suffix.len() * 128);
    rotated_buf.extend_from_slice(&wal_header_bytes(
        snap.last_included_index,
        snap.last_included_term,
    ));
    encode_hard_state_record(&mut rotated_buf, hs);
    for entry in suffix {
        if entry.index > snap.last_included_index {
            encode_entry_record(&mut rotated_buf, entry)?;
        }
    }

    let wal_tmp = dir.join(WAL_TMP_NAME);
    let wal_path = dir.join(WAL_FILE_NAME);
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&wal_tmp)
            .map_err(io_err)?;
        f.write_all(&rotated_buf).map_err(io_err)?;
        if durability == WalDurability::Fdatasync {
            f.sync_all().map_err(io_err)?;
        }
    }
    fs::rename(&wal_tmp, &wal_path).map_err(io_err)?;
    if durability == WalDurability::Fdatasync {
        sync_dir(dir)?;
    }

    let mut new_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&wal_path)
        .map_err(io_err)?;
    let new_len = new_file.seek(SeekFrom::End(0)).map_err(io_err)?;
    Ok((new_file, new_len))
}

fn merge_hard_state(wal_hs: HardState, snap_hs: HardState) -> Result<HardState, RaftError> {
    match wal_hs.term.cmp(&snap_hs.term) {
        std::cmp::Ordering::Greater => Ok(wal_hs),
        std::cmp::Ordering::Less => Ok(snap_hs),
        std::cmp::Ordering::Equal => {
            if let (Some(w), Some(s)) = (wal_hs.voted_for, snap_hs.voted_for)
                && w != s
            {
                return Err(RaftError::Corruption(format!(
                    "conflicting HardState votes in term {}: wal={w}, snap={s}",
                    wal_hs.term.0
                )));
            }
            Ok(HardState {
                term: wal_hs.term,
                voted_for: wal_hs.voted_for.or(snap_hs.voted_for),
            })
        }
    }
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
    snapshot: Option<&Snapshot>,
) -> Result<(File, u64, HardState, Vec<LogEntry>, bool), RaftError> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io_err)?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).map_err(io_err)?;

    let (snap_index, snap_term) = snapshot.map_or((0, LeaderTerm(0)), |s| {
        (s.last_included_index, s.last_included_term)
    });

    if raw.is_empty() {
        file.seek(SeekFrom::Start(0)).map_err(io_err)?;
        file.write_all(&wal_header_bytes(snap_index, snap_term))
            .map_err(io_err)?;
        file.sync_all().map_err(io_err)?;
        return Ok((
            file,
            WAL_HEADER_LEN as u64,
            HardState::default(),
            Vec::new(),
            false,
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
    if raw[6..8] != [0, 0] {
        return Err(RaftError::Corruption(
            "non-zero reserved bytes in raft WAL header".into(),
        ));
    }
    let wal_base_index = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let wal_base_term = LeaderTerm(u64::from_le_bytes(raw[16..24].try_into().unwrap()));
    if (wal_base_index == 0) != (wal_base_term.0 == 0) {
        return Err(RaftError::Corruption(format!(
            "inconsistent raft WAL base header: base_index={wal_base_index}, base_term={}",
            wal_base_term.0
        )));
    }

    let mut hard_state = HardState::default();
    let mut raw_entries: Vec<LogEntry> = Vec::new();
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
                raw_entries.retain(|e| e.index <= keep_up_to);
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
                let expected_idx = raw_entries
                    .last()
                    .map_or(wal_base_index + 1, |prev| prev.index + 1);
                if index != expected_idx {
                    return Err(RaftError::Corruption(format!(
                        "non-contiguous raft WAL entry index: expected {expected_idx}, got {index}"
                    )));
                }
                raw_entries.push(LogEntry {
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

    // Reconcile WAL lineage against `raft.snap` (handles crash between `raft.snap`
    // rename and `raft.wal` rotation without ever retaining stale conflicting entries).
    let (entries, needs_rotation) = match snapshot {
        None => {
            if wal_base_index != 0 {
                return Err(RaftError::Corruption(format!(
                    "raft WAL has non-zero base_index {wal_base_index} without raft.snap"
                )));
            }
            (raw_entries, false)
        }
        Some(snap) => {
            if wal_base_index > snap.last_included_index {
                return Err(RaftError::Corruption(format!(
                    "raft WAL base_index {wal_base_index} exceeds snapshot index {}",
                    snap.last_included_index
                )));
            }
            if wal_base_index == snap.last_included_index
                && wal_base_term == snap.last_included_term
            {
                (raw_entries, false)
            } else if wal_base_index == snap.last_included_index {
                // Unrotated WAL from a different snapshot term at the same index: discard stale suffix.
                (Vec::new(), true)
            } else {
                // `wal_base_index < snap.last_included_index`: unrotated pre-snapshot WAL.
                // Retain entries > snap_index ONLY if the WAL has an entry at `snap_index`
                // with matching term == `snap.last_included_term`.
                let matches_snap = raw_entries
                    .iter()
                    .find(|e| e.index == snap.last_included_index)
                    .is_some_and(|e| e.term == snap.last_included_term);
                if matches_snap {
                    let suffix = raw_entries
                        .into_iter()
                        .filter(|e| e.index > snap.last_included_index)
                        .collect();
                    (suffix, true)
                } else {
                    (Vec::new(), true)
                }
            }
        }
    };

    Ok((file, valid_len, hard_state, entries, needs_rotation))
}

/// Build the 24-byte `RVLS` v3 header and small metadata prefix (`40 + cfg_len` bytes)
/// while computing the IEEE CRC-32 incrementally over `meta_prefix || snap.data` with
/// zero copy of `snap.data`.
fn prepare_snapshot_file_headers(
    snap: &Snapshot,
    hs: HardState,
) -> Result<([u8; SNAP_HEADER_LEN], Vec<u8>, u64), RaftError> {
    let cfg_bytes = snap.config.encode();
    let cfg_len = u32::try_from(cfg_bytes.len())
        .map_err(|_| RaftError::Snapshot("snapshot config too large".into()))?;
    let data_len = u32::try_from(snap.data.len())
        .map_err(|_| RaftError::Snapshot("snapshot data too large".into()))?;
    let payload_len = 40u64
        .checked_add(cfg_bytes.len() as u64)
        .and_then(|v| v.checked_add(snap.data.len() as u64))
        .ok_or_else(|| RaftError::Snapshot("snapshot payload_len overflow".into()))?;

    let mut meta_prefix = Vec::with_capacity(40 + cfg_bytes.len());
    meta_prefix.extend_from_slice(&snap.last_included_index.to_le_bytes());
    meta_prefix.extend_from_slice(&snap.last_included_term.0.to_le_bytes());
    meta_prefix.extend_from_slice(&hs.term.0.to_le_bytes());
    meta_prefix.extend_from_slice(&hs.voted_for.unwrap_or(0).to_le_bytes());
    meta_prefix.extend_from_slice(&cfg_len.to_le_bytes());
    meta_prefix.extend_from_slice(&cfg_bytes);
    meta_prefix.extend_from_slice(&data_len.to_le_bytes());

    let crc = crc32_update(crc32_update(0, &meta_prefix), &snap.data);

    let mut hdr = [0u8; SNAP_HEADER_LEN];
    hdr[0..4].copy_from_slice(&SNAP_MAGIC);
    hdr[4..6].copy_from_slice(&SNAP_VERSION.to_le_bytes());
    // hdr[6..8] reserved zero
    hdr[8..16].copy_from_slice(&payload_len.to_le_bytes());
    hdr[16..20].copy_from_slice(&crc.to_le_bytes());
    // hdr[20..24] reserved zero

    let total_len = (SNAP_HEADER_LEN as u64)
        .checked_add(payload_len)
        .ok_or_else(|| RaftError::Snapshot("snapshot total length overflow".into()))?;
    Ok((hdr, meta_prefix, total_len))
}

#[cfg(test)]
fn encode_snapshot_file(snap: &Snapshot, hs: HardState) -> Result<Vec<u8>, RaftError> {
    let (hdr, meta_prefix, total_len) = prepare_snapshot_file_headers(snap, hs)?;
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&meta_prefix);
    out.extend_from_slice(&snap.data);
    Ok(out)
}

/// Stream-read and verify `raft.snap` directly from disk without allocating a duplicate
/// full-file buffer alongside the returned `Snapshot::data`.
fn read_snapshot_file(path: &Path) -> Result<(Snapshot, HardState), RaftError> {
    let mut f = File::open(path).map_err(io_err)?;
    let file_len = f.metadata().map_err(io_err)?.len();
    if file_len < SNAP_HEADER_LEN as u64 {
        return Err(RaftError::Corruption(format!(
            "raft snapshot header truncated: {file_len} bytes"
        )));
    }
    let mut hdr = [0u8; SNAP_HEADER_LEN];
    f.read_exact(&mut hdr).map_err(io_err)?;
    if hdr[0..4] != SNAP_MAGIC {
        return Err(RaftError::Corruption(format!(
            "invalid raft snapshot magic: {:?}",
            &hdr[0..4]
        )));
    }
    let version = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
    if version != SNAP_VERSION {
        return Err(RaftError::Corruption(format!(
            "unsupported raft snapshot version: {version}"
        )));
    }
    if hdr[6..8] != [0, 0] || hdr[20..24] != [0, 0, 0, 0] {
        return Err(RaftError::Corruption(
            "non-zero reserved bytes in raft snapshot header".into(),
        ));
    }
    let payload_len = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
    let expected_crc = u32::from_le_bytes(hdr[16..20].try_into().unwrap());
    let expected_total = (SNAP_HEADER_LEN as u64)
        .checked_add(payload_len)
        .ok_or_else(|| RaftError::Corruption("raft snapshot total length overflow".into()))?;
    if file_len != expected_total {
        return Err(RaftError::Corruption(format!(
            "raft snapshot length mismatch: expected {expected_total}, got {file_len}"
        )));
    }
    if payload_len < 40 {
        return Err(RaftError::Corruption(
            "raft snapshot payload too short".into(),
        ));
    }

    let mut fixed = [0u8; 36];
    f.read_exact(&mut fixed).map_err(io_err)?;
    let last_included_index = u64::from_le_bytes(fixed[0..8].try_into().unwrap());
    let last_included_term = LeaderTerm(u64::from_le_bytes(fixed[8..16].try_into().unwrap()));
    let hs_term = LeaderTerm(u64::from_le_bytes(fixed[16..24].try_into().unwrap()));
    let hs_voted_raw = u64::from_le_bytes(fixed[24..32].try_into().unwrap());
    let hard_state = HardState {
        term: hs_term,
        voted_for: if hs_voted_raw == 0 {
            None
        } else {
            Some(hs_voted_raw)
        },
    };
    let cfg_len = u32::from_le_bytes(fixed[32..36].try_into().unwrap()) as usize;
    let cfg_end = 36u64
        .checked_add(cfg_len as u64)
        .ok_or_else(|| RaftError::Corruption("snapshot cfg_len overflow".into()))?;
    if cfg_end.saturating_add(4) > payload_len {
        return Err(RaftError::Corruption(
            "raft snapshot config truncated".into(),
        ));
    }
    let mut cfg_bytes = vec![0u8; cfg_len];
    f.read_exact(&mut cfg_bytes).map_err(io_err)?;
    let config =
        ClusterConfig::decode(&cfg_bytes).map_err(|e| RaftError::Corruption(e.to_string()))?;

    let mut data_len_buf = [0u8; 4];
    f.read_exact(&mut data_len_buf).map_err(io_err)?;
    let data_len = u32::from_le_bytes(data_len_buf) as usize;
    if data_len > MAX_TOTAL_SNAPSHOT_BYTES {
        return Err(RaftError::Corruption(format!(
            "raft snapshot data_len {data_len} exceeds MAX_TOTAL_SNAPSHOT_BYTES"
        )));
    }
    let data_end = cfg_end
        .checked_add(4)
        .and_then(|v| v.checked_add(data_len as u64))
        .ok_or_else(|| RaftError::Corruption("snapshot data_len overflow".into()))?;
    if data_end != payload_len {
        return Err(RaftError::Corruption(format!(
            "raft snapshot data length mismatch: expected {data_end}, got {payload_len}"
        )));
    }

    let mut data = vec![0u8; data_len];
    f.read_exact(&mut data).map_err(io_err)?;

    let mut crc = crc32_update(0, &fixed);
    crc = crc32_update(crc, &cfg_bytes);
    crc = crc32_update(crc, &data_len_buf);
    crc = crc32_update(crc, &data);
    if crc != expected_crc {
        return Err(RaftError::Corruption(format!(
            "raft snapshot CRC mismatch: expected {expected_crc:#010x}, got {crc:#010x}"
        )));
    }

    Ok((
        Snapshot {
            last_included_index,
            last_included_term,
            config,
            data: data.into(),
        },
        hard_state,
    ))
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
            data: b"snap-state-at-2".to_vec().into(),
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

    #[test]
    fn wal_crash_between_snap_rename_and_wal_rotate_discards_conflicting_suffix() {
        let dir = TempDir::new("crash-conflict");
        let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);

        // 1. Write an old-term WAL with entries 1..=6 in term 1 and HardState (term=1, voted_for=1).
        {
            let (mut wal, _) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
            wal.apply_persist_group(&[PersistRequest {
                persist_id: 1,
                hard_state: Some(HardState {
                    term: LeaderTerm(1),
                    voted_for: Some(1),
                }),
                truncate_after: None,
                entries: (1..=6)
                    .map(|i| make_entry(i, 1, format!("old-{i}").as_bytes()))
                    .collect(),
                snapshot: None,
                snapshot_suffix: Vec::new(),
            }])
            .unwrap();
        }

        // 2. Simulate crash right after renaming `raft.snap` (index=3, term=2, hs=(5, Some(2)))
        //    BEFORE `raft.wal` was rotated.
        let snap = Snapshot {
            last_included_index: 3,
            last_included_term: LeaderTerm(2),
            config: cfg,
            data: b"new-leader-snap".to_vec().into(),
        };
        let snap_hs = HardState {
            term: LeaderTerm(5),
            voted_for: Some(2),
        };
        let snap_bytes = encode_snapshot_file(&snap, snap_hs).unwrap();
        fs::write(dir.0.join(SNAP_FILE_NAME), &snap_bytes).unwrap();

        // 3. Recovery must discard stale conflicting entries 4..=6, preserve snap's HardState,
        //    and finish rotating `raft.wal` so a subsequent append at index 4 succeeds cleanly.
        {
            let (mut wal, rec) =
                RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
            assert_eq!(rec.snapshot, Some(snap.clone()));
            assert_eq!(rec.hard_state, snap_hs);
            assert!(
                rec.entries.is_empty(),
                "stale conflicting WAL entries must be discarded, got {:?}",
                rec.entries
            );

            wal.apply_persist_group(&[PersistRequest {
                persist_id: 2,
                hard_state: None,
                truncate_after: None,
                entries: vec![make_entry(4, 5, b"new-entry-4")],
                snapshot: None,
                snapshot_suffix: Vec::new(),
            }])
            .unwrap();
        }

        // 4. Second restart verifies the rotated WAL + appended entry 4 recover cleanly.
        let (_, rec2) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
        assert_eq!(rec2.snapshot, Some(snap));
        assert_eq!(rec2.hard_state, snap_hs);
        assert_eq!(rec2.entries, vec![make_entry(4, 5, b"new-entry-4")]);
    }

    #[test]
    fn wal_crash_between_snap_rename_and_wal_rotate_keeps_matching_suffix() {
        let dir = TempDir::new("crash-match");
        let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);

        // 1. Write WAL with entries 1..=5 in term 2.
        {
            let (mut wal, _) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
            wal.apply_persist_group(&[PersistRequest {
                persist_id: 1,
                hard_state: Some(HardState {
                    term: LeaderTerm(2),
                    voted_for: Some(1),
                }),
                truncate_after: None,
                entries: (1..=5)
                    .map(|i| make_entry(i, 2, format!("ok-{i}").as_bytes()))
                    .collect(),
                snapshot: None,
                snapshot_suffix: Vec::new(),
            }])
            .unwrap();
        }

        // 2. Simulate crash after renaming `raft.snap` for local compaction at (3, term=2).
        let snap = Snapshot {
            last_included_index: 3,
            last_included_term: LeaderTerm(2),
            config: cfg,
            data: b"compact-at-3".to_vec().into(),
        };
        let snap_hs = HardState {
            term: LeaderTerm(2),
            voted_for: Some(1),
        };
        fs::write(
            dir.0.join(SNAP_FILE_NAME),
            encode_snapshot_file(&snap, snap_hs).unwrap(),
        )
        .unwrap();

        // 3. Recovery must keep matching suffix entries 4..=5 and allow appending entry 6.
        {
            let (mut wal, rec) =
                RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
            assert_eq!(rec.snapshot, Some(snap.clone()));
            assert_eq!(rec.hard_state, snap_hs);
            assert_eq!(
                rec.entries,
                vec![make_entry(4, 2, b"ok-4"), make_entry(5, 2, b"ok-5")]
            );
            wal.apply_persist_group(&[PersistRequest {
                persist_id: 2,
                hard_state: None,
                truncate_after: None,
                entries: vec![make_entry(6, 2, b"ok-6")],
                snapshot: None,
                snapshot_suffix: Vec::new(),
            }])
            .unwrap();
        }

        let (_, rec2) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
        assert_eq!(rec2.snapshot, Some(snap));
        assert_eq!(
            rec2.entries,
            vec![
                make_entry(4, 2, b"ok-4"),
                make_entry(5, 2, b"ok-5"),
                make_entry(6, 2, b"ok-6"),
            ]
        );
    }

    #[test]
    fn wal_rejects_snapshot_without_hard_state_and_writer_poisons_on_error() {
        let dir = TempDir::new("writer-poison");
        let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);
        let (wal, _) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();

        let (ack_tx, ack_rx) = mpsc::channel::<Result<PersistAck, RaftError>>();
        let mut writer = WalWriter::spawn(wal, move |res| ack_tx.send(res).is_ok());

        // Batch 1: invalid snapshot request missing HardState -> MUST fail and poison writer.
        let bad_snap = Snapshot {
            last_included_index: 1,
            last_included_term: LeaderTerm(1),
            config: cfg,
            data: vec![1, 2, 3].into(),
        };
        writer
            .enqueue(PersistRequest {
                persist_id: 1,
                hard_state: None,
                truncate_after: None,
                entries: Vec::new(),
                snapshot: Some(bad_snap),
                snapshot_suffix: Vec::new(),
            })
            .unwrap();

        let first_ack = ack_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("receive error ack");
        assert!(
            matches!(first_ack, Err(RaftError::Corruption(_))),
            "missing HardState on snapshot must error, got {first_ack:?}"
        );

        // Wait briefly for the writer thread to observe poisoning and exit, then verify
        // a subsequent valid batch is rejected and NEVER persisted.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut rejected = false;
        while std::time::Instant::now() < deadline {
            if writer
                .enqueue(PersistRequest {
                    persist_id: 2,
                    hard_state: Some(HardState {
                        term: LeaderTerm(2),
                        voted_for: Some(1),
                    }),
                    truncate_after: None,
                    entries: vec![make_entry(1, 2, b"must-not-persist")],
                    snapshot: None,
                    snapshot_suffix: Vec::new(),
                })
                .is_err()
            {
                rejected = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            rejected,
            "poisoned WalWriter must reject subsequent enqueues"
        );
        writer.shutdown_graceful();

        // Disk state must NOT contain the entry from batch 2.
        let (_, rec) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
        assert!(rec.entries.is_empty());
        assert_eq!(rec.hard_state, HardState::default());
    }

    #[test]
    fn wal_streaming_snapshot_write_matches_v3_binary_format() {
        let dir = TempDir::new("stream-snap-v3");
        let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);
        let payload: Vec<u8> = (0..262_144).map(|i| (i % 251) as u8).collect();
        let snap = Snapshot {
            last_included_index: 42,
            last_included_term: LeaderTerm(7),
            config: cfg,
            data: payload.into(),
        };
        let hs = HardState {
            term: LeaderTerm(7),
            voted_for: Some(1),
        };
        {
            let (mut wal, _) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
            wal.apply_persist_group(&[PersistRequest {
                persist_id: 1,
                hard_state: Some(hs),
                truncate_after: None,
                entries: Vec::new(),
                snapshot: Some(snap.clone()),
                snapshot_suffix: Vec::new(),
            }])
            .unwrap();
        }

        let on_disk = fs::read(dir.0.join(SNAP_FILE_NAME)).unwrap();
        let expected = encode_snapshot_file(&snap, hs).unwrap();
        assert_eq!(
            on_disk, expected,
            "streaming write_snapshot_and_rotate must be byte-for-byte identical to RVLS v3 format"
        );

        let (_, rec) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
        assert_eq!(rec.snapshot, Some(snap));
        assert_eq!(rec.hard_state, hs);
    }

    #[test]
    fn wal_open_cleans_up_leftover_async_snapshot_temp_files() {
        let dir = TempDir::new("async-snap-tmp-cleanup");
        let stale_tmp = async_snapshot_tmp_path(&dir.0, 17, LeaderTerm(3), 9);
        fs::write(&stale_tmp, b"partial-async-snapshot-bytes").unwrap();
        assert!(stale_tmp.exists());

        let _ = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
        assert!(
            !stale_tmp.exists(),
            "open_and_recover must remove leftover raft.snap.<idx>.<term>.<seq>.tmp files"
        );
    }

    #[test]
    fn wal_refuses_version_2_wal_and_snapshot_at_open_naming_version_found() {
        assert_eq!(WAL_VERSION, 3);
        assert_eq!(SNAP_VERSION, 3);

        // 1. Hand-crafted version 2 `RVLW` WAL header is refused at open and names version 2.
        let wal_dir = TempDir::new("refuse-wal-v2");
        let mut wal_hdr = [0u8; WAL_HEADER_LEN];
        wal_hdr[0..4].copy_from_slice(&WAL_MAGIC);
        wal_hdr[4..6].copy_from_slice(&2u16.to_le_bytes());
        fs::write(wal_dir.0.join(WAL_FILE_NAME), wal_hdr).unwrap();

        let err = match RaftWal::open_and_recover(&wal_dir.0, WalDurability::Fdatasync) {
            Ok(_) => panic!("v2 WAL must be refused at open"),
            Err(e) => e,
        };
        match err {
            RaftError::Corruption(msg) => {
                assert!(
                    msg.contains('2'),
                    "WAL version error must name version found (2), got: {msg}"
                );
            }
            other => panic!("expected RaftError::Corruption for v2 WAL, got {other:?}"),
        }

        // 2. Hand-crafted version 2 `RVLS` snapshot header is refused at open and names version 2.
        let snap_dir = TempDir::new("refuse-snap-v2");
        let payload = [0u8; 40];
        let crc = crc32_ieee(&payload);
        let mut snap_file = Vec::with_capacity(SNAP_HEADER_LEN + payload.len());
        snap_file.extend_from_slice(&SNAP_MAGIC);
        snap_file.extend_from_slice(&2u16.to_le_bytes());
        snap_file.extend_from_slice(&0u16.to_le_bytes());
        snap_file.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        snap_file.extend_from_slice(&crc.to_le_bytes());
        snap_file.extend_from_slice(&0u32.to_le_bytes());
        snap_file.extend_from_slice(&payload);
        fs::write(snap_dir.0.join(SNAP_FILE_NAME), &snap_file).unwrap();

        let err = match RaftWal::open_and_recover(&snap_dir.0, WalDurability::Fdatasync) {
            Ok(_) => panic!("v2 snapshot must be refused at open"),
            Err(e) => e,
        };
        match err {
            RaftError::Corruption(msg) => {
                assert!(
                    msg.contains('2'),
                    "snapshot version error must name version found (2), got: {msg}"
                );
            }
            other => panic!("expected RaftError::Corruption for v2 snapshot, got {other:?}"),
        }

        // 3. RaftNode::spawn surfaces both refusals as startup errors rather than empty state.
        use crate::raft::node::{BoundRaftNode, NoopStateMachine, RaftConfig, RaftNode};
        for dir in [&wal_dir.0, &snap_dir.0] {
            let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
            let cfg = RaftConfig::new(
                1,
                ClusterConfig::voters_only(vec![(1, bound.addr)]),
                WalDurability::Fdatasync,
                Some(dir.clone()),
            );
            let spawn_err = match RaftNode::spawn(cfg, NoopStateMachine, Some(bound)) {
                Ok(_) => panic!("RaftNode::spawn must refuse v2 state dir"),
                Err(e) => e,
            };
            match spawn_err {
                RaftError::Corruption(msg) => assert!(msg.contains('2'), "{msg}"),
                other => panic!("expected RaftError::Corruption on spawn, got {other:?}"),
            }
        }
    }
}
