//! Dedicated async group-commit WAL and crash-safe atomic snapshot storage for Raft.
//!
//! Layout inside a node's `state_dir`:
//! - `raft.wal`: append-only IEEE CRC-32 framed records (`RVLW` file header, `RREC` record frames).
//!   With `fdatasync` durability the file is grown [`WAL_EXTENT`] at a time with written zeros,
//!   so an append changes neither its size nor its block map; the space after the last record
//!   reads as zero. Where the log ends is decided from the records, not from the file's length
//!   (see `recover_existing_wal`).
//! - `raft.snap`: atomic temp + `fsync` + `rename` snapshot (`RVLS` header + CRC-32).
//!
//! The dedicated [`WalWriter`] background thread receives [`PersistRequest`] batches over an
//! `mpsc` channel, coalesces every queued batch via a `try_recv` drain loop into a single
//! `write_all` + single `File::sync_data()` (`fdatasync`), and sends a single coalesced
//! [`PersistAck`] back to the Raft actor thread.

use std::collections::hash_map::RandomState;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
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
const WAL_VERSION: u16 = 4;
/// Fixed 32-byte WAL file header:
/// `magic[4] + version[2] + reserved[2] + base_index[8] + base_term[8] + salt[8]`.
const WAL_HEADER_LEN: usize = 32;

const REC_MAGIC: [u8; 4] = *b"RREC";
/// `magic[4] + body_len[4] + body_crc32[4] + group_start[8] + prefix_crc32[4]`. `group_start` is
/// the file offset of the first record written by the same group commit. Both checksums are
/// seeded from the file's salt. The second covers the 20 bytes before it, so a prefix this
/// file's writer wrote can be told from payload bytes without reading a body.
const REC_PREFIX_LEN: usize = 24;

/// Step by which the WAL file is grown under `fdatasync` durability.
pub const WAL_EXTENT: u64 = 1 << 20;

/// Unit a device is assumed to write whole or not at all.
const SECTOR: usize = 512;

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

/// How the WAL file is grown ahead of appends under `fdatasync` durability.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WalGrowth {
    /// The file is exactly as long as its records; every append extends it.
    PerAppend,
    /// The file's length is raised to the next multiple of the extent (a hole).
    SetLen(u64),
    /// The next extent is written as zeros and synced once, so appends overwrite allocated blocks.
    ZeroFill(u64),
}

impl WalGrowth {
    /// Chosen by `benches/wal_growth.rs`; the record is in the crate's `BENCHMARKS.md`.
    pub const DEFAULT: Self = Self::ZeroFill(WAL_EXTENT);
}

/// Checksum seeds of one WAL file, taken from the two halves of its salt.
#[derive(Copy, Clone)]
struct Seeds {
    body: u32,
    prefix: u32,
}

impl Seeds {
    fn from_salt(salt: &[u8]) -> Self {
        Self {
            body: crc32_ieee(&salt[0..4]),
            prefix: crc32_ieee(&salt[4..8]),
        }
    }
}

/// What the records one group commit writes have in common.
#[derive(Copy, Clone)]
struct GroupCtx {
    seeds: Seeds,
    group_start: u64,
}

/// Synchronous file-backed Raft WAL + atomic snapshot store.
///
/// Normally owned exclusively by the dedicated [`WalWriter`] background thread.
pub struct RaftWal {
    dir: PathBuf,
    durability: WalDurability,
    file: File,
    committed_len: u64,
    reserved_len: u64,
    growth: WalGrowth,
    seeds: Seeds,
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
        Self::open_with_growth(dir, durability, WalGrowth::DEFAULT)
    }

    /// [`Self::open_and_recover`] with a chosen growth method, for the benchmark that compares
    /// them and for tests that want small extents.
    #[doc(hidden)]
    pub fn open_with_growth(
        dir: impl AsRef<Path>,
        durability: WalDurability,
        growth: WalGrowth,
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
        let (mut open, wal_hs, entries, needs_wal_rotation) = if wal_path.is_file() {
            recover_existing_wal(&wal_path, snapshot.as_ref())?
        } else {
            let (base_idx, base_term) = snapshot.as_ref().map_or((0, LeaderTerm(0)), |s| {
                (s.last_included_index, s.last_included_term)
            });
            let open = create_fresh_wal(&wal_path, base_idx, base_term)?;
            sync_dir(&dir)?;
            (open, HardState::default(), Vec::new(), false)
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
            drop(open);
            open = rotate_wal_file(&dir, durability, snap, hard_state, &entries)?;
        }

        let mut wal = Self {
            dir,
            durability,
            file: open.file,
            committed_len: open.len,
            reserved_len: open.reserved_len,
            growth,
            seeds: open.seeds,
            stage: Vec::with_capacity(1024 * 1024),
            bytes_written: Arc::new(AtomicU64::new(0)),
            sync_count: Arc::new(AtomicU64::new(0)),
        };
        wal.reserve(wal.committed_len + 1).map_err(io_err)?;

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

    fn group_ctx(&self) -> GroupCtx {
        GroupCtx {
            seeds: self.seeds,
            group_start: self.committed_len,
        }
    }

    fn adopt(&mut self, open: OpenWal) {
        self.file = open.file;
        self.committed_len = open.len;
        self.reserved_len = open.reserved_len;
        self.seeds = open.seeds;
    }

    /// Make the file at least `end` bytes long, in whole extents, with zeros after the records.
    fn reserve(&mut self, end: u64) -> std::io::Result<()> {
        if self.durability != WalDurability::Fdatasync || end <= self.reserved_len {
            return Ok(());
        }
        match self.growth {
            WalGrowth::PerAppend => {}
            WalGrowth::SetLen(extent) => {
                let reserved = end.next_multiple_of(extent);
                self.file.set_len(reserved)?;
                self.reserved_len = reserved;
            }
            WalGrowth::ZeroFill(extent) => {
                let reserved = end.next_multiple_of(extent);
                let zeros = vec![0u8; (reserved - self.reserved_len) as usize];
                self.file.write_all_at(&zeros, self.reserved_len)?;
                self.file.sync_data()?;
                self.reserved_len = reserved;
            }
        }
        Ok(())
    }

    /// Write the staged records as one group: one `write_all`, one `fdatasync`.
    fn flush_staged(&mut self) -> Result<(), RaftError> {
        if self.stage.is_empty() {
            return Ok(());
        }
        let end = self.committed_len + self.stage.len() as u64;
        let written = (|| {
            self.reserve(end)?;
            self.file.write_all(&self.stage)?;
            if self.durability == WalDurability::Fdatasync {
                self.file.sync_data()?;
                self.sync_count.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        })();
        if let Err(err) = written {
            let _ = self.file.set_len(self.committed_len);
            let _ = self.file.seek(SeekFrom::Start(self.committed_len));
            self.reserved_len = self.committed_len;
            return Err(io_err(err));
        }
        self.bytes_written
            .fetch_add(end - self.committed_len, Ordering::Relaxed);
        self.committed_len = end;
        self.reserved_len = self.reserved_len.max(end);
        Ok(())
    }

    /// Persist a coalesced group of [`PersistRequest`]s in a single `write_all`
    /// plus a single `File::sync_data()` (when [`WalDurability::Fdatasync`]).
    pub fn apply_persist_group(&mut self, batch: &[PersistRequest]) -> Result<(), RaftError> {
        if batch.is_empty() || self.durability == WalDurability::InMemory {
            return Ok(());
        }

        self.stage.clear();
        let mut ctx = self.group_ctx();
        for req in batch {
            if let Some(snap) = &req.snapshot {
                // Snapshot + WAL rotation supersedes any earlier staged WAL writes in this group.
                self.stage.clear();
                let hs = req.hard_state.ok_or_else(|| {
                    RaftError::Corruption("snapshot persist request missing HardState".into())
                })?;
                self.write_snapshot_and_rotate(snap, hs, &req.snapshot_suffix)?;
                ctx = self.group_ctx();
                continue;
            }
            if let Some(hs) = req.hard_state {
                encode_hard_state_record(&mut self.stage, ctx, hs);
            }
            if let Some(keep_up_to) = req.truncate_after {
                encode_truncate_record(&mut self.stage, ctx, keep_up_to);
            }
            for entry in &req.entries {
                encode_entry_record(&mut self.stage, ctx, entry)?;
            }
        }

        self.flush_staged()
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

        let open = rotate_wal_file(&self.dir, self.durability, snap, effective_hs, suffix)?;
        if self.durability == WalDurability::Fdatasync {
            self.sync_count.fetch_add(1, Ordering::Relaxed);
        }
        self.bytes_written.fetch_add(open.len, Ordering::Relaxed);
        self.adopt(open);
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

        let open = rotate_wal_file(&self.dir, self.durability, snap, effective_hs, suffix)?;
        if self.durability == WalDurability::Fdatasync {
            self.sync_count.fetch_add(1, Ordering::Relaxed);
        }
        self.bytes_written.fetch_add(open.len, Ordering::Relaxed);
        self.adopt(open);
        Ok(())
    }

    fn apply_writer_batch(&mut self, batch: &mut [WalBatchItem]) -> Result<(), RaftError> {
        if batch.is_empty() || self.durability == WalDurability::InMemory {
            return Ok(());
        }

        self.stage.clear();
        let mut ctx = self.group_ctx();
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
                        ctx = self.group_ctx();
                        continue;
                    }
                    if let Some(hs) = req.hard_state {
                        encode_hard_state_record(&mut self.stage, ctx, hs);
                    }
                    if let Some(keep_up_to) = req.truncate_after {
                        encode_truncate_record(&mut self.stage, ctx, keep_up_to);
                    }
                    for entry in &req.entries {
                        encode_entry_record(&mut self.stage, ctx, entry)?;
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
                    ctx = self.group_ctx();
                }
            }
        }

        self.flush_staged()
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

/// An open WAL file with its cursor at the end of its records.
struct OpenWal {
    file: File,
    len: u64,
    reserved_len: u64,
    seeds: Seeds,
}

/// A header for a new WAL file and the checksum seeds of its records. The salt is new for every
/// file, so bytes that are not this file's records do not pass as its records.
fn new_wal_header(base_index: u64, base_term: LeaderTerm) -> ([u8; WAL_HEADER_LEN], Seeds) {
    let salt = RandomState::new().build_hasher().finish().to_le_bytes();
    let mut hdr = [0u8; WAL_HEADER_LEN];
    hdr[0..4].copy_from_slice(&WAL_MAGIC);
    hdr[4..6].copy_from_slice(&WAL_VERSION.to_le_bytes());
    // hdr[6..8] reserved zero
    hdr[8..16].copy_from_slice(&base_index.to_le_bytes());
    hdr[16..24].copy_from_slice(&base_term.0.to_le_bytes());
    hdr[24..32].copy_from_slice(&salt);
    (hdr, Seeds::from_salt(&salt))
}

fn create_fresh_wal(
    path: &Path,
    base_index: u64,
    base_term: LeaderTerm,
) -> Result<OpenWal, RaftError> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(io_err)?;
    let (hdr, seeds) = new_wal_header(base_index, base_term);
    file.write_all(&hdr).map_err(io_err)?;
    file.sync_all().map_err(io_err)?;
    Ok(OpenWal {
        file,
        len: WAL_HEADER_LEN as u64,
        reserved_len: WAL_HEADER_LEN as u64,
        seeds,
    })
}

fn rotate_wal_file(
    dir: &Path,
    durability: WalDurability,
    snap: &Snapshot,
    hs: HardState,
    suffix: &[LogEntry],
) -> Result<OpenWal, RaftError> {
    let mut rotated_buf = Vec::with_capacity(WAL_HEADER_LEN + 64 + suffix.len() * 128);
    let (hdr, seeds) = new_wal_header(snap.last_included_index, snap.last_included_term);
    rotated_buf.extend_from_slice(&hdr);
    let ctx = GroupCtx {
        seeds,
        group_start: WAL_HEADER_LEN as u64,
    };
    encode_hard_state_record(&mut rotated_buf, ctx, hs);
    for entry in suffix {
        if entry.index > snap.last_included_index {
            encode_entry_record(&mut rotated_buf, ctx, entry)?;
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

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&wal_path)
        .map_err(io_err)?;
    let len = file.seek(SeekFrom::End(0)).map_err(io_err)?;
    Ok(OpenWal {
        file,
        len,
        reserved_len: len,
        seeds,
    })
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

fn prefix_crc(seeds: Seeds, prefix: &[u8]) -> u32 {
    crc32_update(seeds.prefix, &prefix[..20])
}

fn write_record_prefix(prefix: &mut [u8], ctx: GroupCtx, body: &[u8]) {
    prefix[0..4].copy_from_slice(&REC_MAGIC);
    prefix[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
    prefix[8..12].copy_from_slice(&crc32_update(ctx.seeds.body, body).to_le_bytes());
    prefix[12..20].copy_from_slice(&ctx.group_start.to_le_bytes());
    let crc = prefix_crc(ctx.seeds, prefix);
    prefix[20..24].copy_from_slice(&crc.to_le_bytes());
}

fn push_framed_record(buf: &mut Vec<u8>, ctx: GroupCtx, body: &[u8]) {
    let mut prefix = [0u8; REC_PREFIX_LEN];
    write_record_prefix(&mut prefix, ctx, body);
    buf.extend_from_slice(&prefix);
    buf.extend_from_slice(body);
}

fn encode_hard_state_record(buf: &mut Vec<u8>, ctx: GroupCtx, hs: HardState) {
    let mut body = [0u8; 17];
    body[0] = REC_KIND_HARD_STATE;
    body[1..9].copy_from_slice(&hs.term.0.to_le_bytes());
    body[9..17].copy_from_slice(&hs.voted_for.unwrap_or(0).to_le_bytes());
    push_framed_record(buf, ctx, &body);
}

fn encode_truncate_record(buf: &mut Vec<u8>, ctx: GroupCtx, keep_up_to: u64) {
    let mut body = [0u8; 9];
    body[0] = REC_KIND_TRUNCATE;
    body[1..9].copy_from_slice(&keep_up_to.to_le_bytes());
    push_framed_record(buf, ctx, &body);
}

fn encode_entry_record(
    buf: &mut Vec<u8>,
    ctx: GroupCtx,
    entry: &LogEntry,
) -> Result<(), RaftError> {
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
    buf.push(REC_KIND_ENTRY);
    buf.extend_from_slice(&entry.index.to_le_bytes());
    buf.extend_from_slice(&entry.term.0.to_le_bytes());
    buf.push(entry.kind as u8);
    buf.extend_from_slice(&(entry.payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(&entry.payload);

    let (prefix, body) = buf[start_prefix..].split_at_mut(REC_PREFIX_LEN);
    write_record_prefix(prefix, ctx, body);
    Ok(())
}

/// Where the record whose prefix is at `offset` ends, judged by the prefix alone.
fn record_end(raw: &[u8], offset: usize) -> Option<usize> {
    let prefix = raw.get(offset..offset.checked_add(REC_PREFIX_LEN)?)?;
    if prefix[0..4] != REC_MAGIC {
        return None;
    }
    let body_len = u32::from_le_bytes(prefix[4..8].try_into().unwrap()) as usize;
    (body_len != 0 && body_len <= MAX_WAL_RECORD_BODY).then_some(offset + REC_PREFIX_LEN + body_len)
}

/// The group and the end of the record whose prefix is at `offset`, if this file's writer wrote
/// that prefix. The body is not read.
fn written_prefix(raw: &[u8], offset: usize, seeds: Seeds) -> Option<(u64, usize)> {
    let end = record_end(raw, offset)?;
    let prefix = &raw[offset..offset + REC_PREFIX_LEN];
    let crc = u32::from_le_bytes(prefix[20..24].try_into().unwrap());
    let group_start = u64::from_le_bytes(prefix[12..20].try_into().unwrap());
    (prefix_crc(seeds, prefix) == crc).then_some((group_start, end))
}

/// The record at `offset`, if those bytes are one: its group's start, its body, and where the
/// next record would begin.
fn read_record(raw: &[u8], offset: usize, seeds: Seeds) -> Option<(u64, &[u8], usize)> {
    let (group_start, end) = written_prefix(raw, offset, seeds)?;
    let body = raw.get(offset + REC_PREFIX_LEN..end)?;
    let crc = u32::from_le_bytes(raw[offset + 8..offset + 12].try_into().unwrap());
    (crc32_update(seeds.body, body) == crc).then_some((group_start, body, end))
}

/// Decide what the bytes from `end` on are, given that they are not all zero and do not begin
/// with a valid record.
///
/// A group commit is written only after the one before it was synced, and the space after the
/// records was zero. So a crash leaves at most one unfinished group there, with at least one
/// sector of its first incomplete record still zero. Anything else is damage to records that
/// were once durable.
///
/// A record of a later group names a group that starts after `end` and not after the record
/// itself. The scan looks at every `RREC` in the tail but reads a body only behind a prefix
/// that verifies under this file's salt and names such a group. The writer wrote those, and its
/// records do not overlap, so the work is one pass over the tail plus each later record once,
/// and no payload can add to it or decide the outcome.
///
/// The body is required on purpose. A verified prefix alone already shows that the writer began
/// a later group, but taking it as evidence would let a payload turn a torn tail into a refusal
/// with one 32-bit guess per forged prefix; with the body it takes two. What that gives up is a
/// double fault: a durable record damaged so that a sector reads zero, followed by a later
/// group of which no whole record survives, is cut as a torn tail.
///
/// Damage to reserved space is judged by where it is: non-zero bytes where the next record's
/// prefix would be are refused, and non-zero bytes further on, in a sector of their own, are
/// cut off as a torn tail.
fn check_unfinished_group(raw: &[u8], end: usize, seeds: Seeds) -> Result<(), RaftError> {
    let mut from = end + 1;
    while let Some(found) = raw[from.min(raw.len())..]
        .windows(REC_MAGIC.len())
        .position(|w| w == REC_MAGIC)
    {
        let at = from + found;
        from = at + 1;
        let Some((group_start, _)) = written_prefix(raw, at, seeds) else {
            continue;
        };
        if group_start > end as u64
            && group_start <= at as u64
            && read_record(raw, at, seeds).is_some()
        {
            return Err(RaftError::Corruption(format!(
                "corrupt raft WAL record at offset {end}: the group commit at offset \
                 {group_start} was written after it"
            )));
        }
    }

    let prefix_end = end + REC_PREFIX_LEN;
    let region_end = match record_end(raw, end) {
        _ if prefix_end > raw.len() => return Ok(()),
        Some(record_end) if record_end > raw.len() => return Ok(()),
        Some(record_end) => record_end,
        None => prefix_end,
    };
    let torn = (end / SECTOR..=(region_end - 1) / SECTOR).any(|sector| {
        let lo = end.max(sector * SECTOR);
        let hi = region_end.min((sector + 1) * SECTOR);
        raw[lo..hi].iter().all(|&b| b == 0)
    });
    if torn {
        Ok(())
    } else {
        Err(RaftError::Corruption(format!(
            "corrupt raft WAL record at offset {end}"
        )))
    }
}

/// Read an existing `raft.wal`.
///
/// Records are read from the header on. The log ends at the first position that does not hold
/// a valid record: cleanly if everything from there on is zero (reserved space, kept as it is),
/// otherwise only if what follows is one unfinished group commit (`check_unfinished_group`), in
/// which case the file is cut there. The file's length says nothing about where the log ends.
fn recover_existing_wal(
    path: &Path,
    snapshot: Option<&Snapshot>,
) -> Result<(OpenWal, HardState, Vec<LogEntry>, bool), RaftError> {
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
        let (hdr, seeds) = new_wal_header(snap_index, snap_term);
        file.write_all(&hdr).map_err(io_err)?;
        file.sync_all().map_err(io_err)?;
        let open = OpenWal {
            file,
            len: WAL_HEADER_LEN as u64,
            reserved_len: WAL_HEADER_LEN as u64,
            seeds,
        };
        return Ok((open, HardState::default(), Vec::new(), false));
    }

    if raw.len() >= 6 && raw[0..4] == WAL_MAGIC {
        let version = u16::from_le_bytes(raw[4..6].try_into().unwrap());
        if version != WAL_VERSION {
            return Err(RaftError::Corruption(format!(
                "unsupported raft WAL version: {version}"
            )));
        }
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
    let seeds = Seeds::from_salt(&raw[24..32]);

    let mut hard_state = HardState::default();
    let mut raw_entries: Vec<LogEntry> = Vec::new();
    let mut offset = WAL_HEADER_LEN;
    let mut group = offset;

    while let Some((group_start, body, record_end)) = read_record(&raw, offset, seeds) {
        if group_start != offset as u64 && group_start != group as u64 {
            return Err(RaftError::Corruption(format!(
                "raft WAL record at offset {offset} names a group commit at offset {group_start}"
            )));
        }
        group = group_start as usize;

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

        offset = record_end;
    }

    let valid_len = offset as u64;
    let mut reserved_len = raw.len() as u64;
    if raw[offset..].iter().any(|&b| b != 0) {
        check_unfinished_group(&raw, offset, seeds)?;
        file.set_len(valid_len).map_err(io_err)?;
        file.sync_all().map_err(io_err)?;
        reserved_len = valid_len;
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

    let open = OpenWal {
        file,
        len: valid_len,
        reserved_len,
        seeds,
    };
    Ok((open, hard_state, entries, needs_rotation))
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
    const SMALL_EXTENT: WalGrowth = WalGrowth::ZeroFill(4096);

    fn group_of(first_index: u64, payload_lens: &[usize]) -> PersistRequest {
        PersistRequest {
            persist_id: first_index,
            hard_state: None,
            truncate_after: None,
            entries: payload_lens
                .iter()
                .enumerate()
                .map(|(i, &len)| make_entry(first_index + i as u64, 1, &vec![0xA5; len]))
                .collect(),
            snapshot: None,
            snapshot_suffix: Vec::new(),
        }
    }

    fn open_small(dir: &Path) -> Result<(RaftWal, RecoveredState), RaftError> {
        RaftWal::open_with_growth(dir, WalDurability::Fdatasync, SMALL_EXTENT)
    }

    /// Commits each group in turn and returns the file as it was before the first group and
    /// after each one, with every entry written.
    fn committed_images(groups: &[&[usize]]) -> (Vec<Vec<u8>>, Vec<LogEntry>) {
        let dir = TempDir::new("images");
        let path = dir.0.join(WAL_FILE_NAME);
        let (mut wal, _) = open_small(&dir.0).unwrap();
        let mut images = vec![fs::read(&path).unwrap()];
        let mut entries = Vec::new();
        for lens in groups {
            let req = group_of(entries.len() as u64 + 1, lens);
            entries.extend(req.entries.iter().cloned());
            wal.apply_persist_group(&[req]).unwrap();
            images.push(fs::read(&path).unwrap());
        }
        (images, entries)
    }

    fn recover_image(image: &[u8]) -> (TempDir, Result<(RaftWal, RecoveredState), RaftError>) {
        let dir = TempDir::new("image");
        fs::write(dir.0.join(WAL_FILE_NAME), image).unwrap();
        let opened = open_small(&dir.0);
        (dir, opened)
    }

    /// Calls `check` with every state a crash can leave while `after` is being written over
    /// `before`: each sector that differs holds its old or its new bytes, in every combination
    /// when at most ten sectors differ and in 2,000 seeded combinations otherwise. With
    /// `short`, the file keeps its old length, as when its extension did not reach the disk.
    fn for_each_crash_state(
        before: &[u8],
        after: &[u8],
        short: bool,
        mut check: impl FnMut(&[u8], &str),
    ) -> usize {
        let mut base = before.to_vec();
        base.resize(after.len(), 0);
        let differing: Vec<usize> = (0..after.len().div_ceil(SECTOR))
            .filter(|&k| {
                let range = k * SECTOR..after.len().min((k + 1) * SECTOR);
                base[range.clone()] != after[range]
            })
            .collect();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let states = if differing.len() <= 10 {
            1usize << differing.len()
        } else {
            2_000
        };
        for state in 0..states {
            let mut image = base.clone();
            let mut written = String::new();
            for (bit, &k) in differing.iter().enumerate() {
                let keep_new = if differing.len() <= 10 {
                    state >> bit & 1 == 1
                } else {
                    next() & 1 == 1
                };
                if keep_new {
                    let range = k * SECTOR..after.len().min((k + 1) * SECTOR);
                    image[range.clone()].copy_from_slice(&after[range]);
                    written.push_str(&format!("{k} "));
                }
            }
            if short {
                image.truncate(before.len());
            }
            check(
                &image,
                &format!("sectors written: [{written}] of {differing:?}, short={short}"),
            );
        }
        states
    }

    /// The last group in `groups` is interrupted in every way; the groups before it were synced.
    fn assert_interrupted_group_recovers(groups: &[&[usize]], short: bool) -> usize {
        let (images, entries) = committed_images(groups);
        let durable = entries.len() - groups[groups.len() - 1].len();
        let before = &images[images.len() - 2];
        let after = &images[images.len() - 1];
        let mut state_no = 0usize;
        for_each_crash_state(before, after, short, |image, what| {
            let (dir, opened) = recover_image(image);
            let (mut wal, rec) = opened.unwrap_or_else(|e| panic!("{what}: {e:?}"));
            let kept = rec.entries.len();
            assert!(kept >= durable, "{what}: lost a synced entry, kept {kept}");
            assert_eq!(rec.entries, entries[..kept], "{what}");

            // Every eighth state also takes a new group and is read back.
            state_no += 1;
            if state_no % 8 == 1 {
                let more = group_of(kept as u64 + 1, &[33, 700]);
                let mut expected = entries[..kept].to_vec();
                expected.extend(more.entries.iter().cloned());
                wal.apply_persist_group(&[more]).unwrap();
                drop(wal);
                let (_, rec) = open_small(&dir.0).unwrap_or_else(|e| panic!("{what}: {e:?}"));
                assert_eq!(rec.entries, expected, "{what}");
            }
        })
    }

    #[test]
    fn wal_recovers_from_every_sector_subset_of_an_interrupted_group() {
        // Records across sector boundaries, a few sectors.
        let n =
            assert_interrupted_group_recovers(&[&[40], &[300, 300], &[100, 700, 50, 400]], false);
        assert!((8..=1024).contains(&n), "{n}");
        // One small record in a sector that already holds synced records.
        assert_eq!(assert_interrupted_group_recovers(&[&[40], &[10]], false), 2);
        // About nine sectors, every combination.
        let n = assert_interrupted_group_recovers(&[&[5], &[900, 900, 900, 900, 600]], false);
        assert!((256..=1024).contains(&n), "{n}");
        // Dozens of sectors, sampled.
        let large = [500usize; 40];
        assert_eq!(
            assert_interrupted_group_recovers(&[&[5, 5], &large], false),
            2_000
        );
    }

    #[test]
    fn wal_recovers_from_an_interrupted_group_that_crosses_an_extent() {
        // 32 + (24 + 22 + 3900) = 3978 bytes synced, so the next group crosses the 4096 extent.
        let groups: [&[usize]; 2] = [&[3900], &[100, 200, 300]];
        let (images, _) = committed_images(&groups);
        assert_eq!((images[1].len(), images[2].len()), (4096, 8192));
        assert!(assert_interrupted_group_recovers(&groups, false) >= 4);
        // The same with the file still at its old length.
        assert!(assert_interrupted_group_recovers(&groups, true) >= 4);

        // 32 + (24 + 22 + 4008) = 4086 bytes synced: the next group's first prefix straddles
        // the old end of the file, and the extension did not reach the disk.
        let groups: [&[usize]; 2] = [&[4008], &[100, 200]];
        assert!(assert_interrupted_group_recovers(&groups, true) >= 2);
        let (images, entries) = committed_images(&groups);
        let mut image = images[2][..4096].to_vec();
        assert_eq!(image[4086..4090], REC_MAGIC);
        let (_dir, opened) = recover_image(&image);
        assert_eq!(opened.unwrap().1.entries, entries[..1]);
        // With the whole record inside the file, a mismatch in it is damage.
        image.extend_from_slice(&images[2][4096..4096 + SECTOR]);
        image[4086 + REC_PREFIX_LEN + 3] ^= 0x10;
        let (_dir, opened) = recover_image(&image);
        assert!(matches!(opened, Err(RaftError::Corruption(_))));
    }

    #[test]
    fn wal_refuses_damage_before_a_later_group() {
        let (images, _) = committed_images(&[&[1200, 900], &[60, 70], &[80]]);
        let image = &images[3];
        let refused = |damaged: &[u8], what: &str| {
            let (_dir, opened) = recover_image(damaged);
            match opened {
                Err(RaftError::Corruption(_)) => {}
                Err(other) => panic!("{what}: {other:?}"),
                Ok((_, rec)) => panic!("{what}: opened with {} entries", rec.entries.len()),
            }
        };

        // One bit in each field of a record of the first group and of the second.
        let second_record = WAL_HEADER_LEN + REC_PREFIX_LEN + 22 + 1200;
        let second_group = images[1].iter().rposition(|&b| b != 0).unwrap() + 1;
        for record in [WAL_HEADER_LEN, second_record, second_group] {
            assert_eq!(image[record..record + 4], REC_MAGIC);
            for (field, at) in [
                ("magic", 0),
                ("body_len", 4),
                ("crc", 8),
                ("group_start", 12),
                ("prefix_crc", 20),
                ("body", REC_PREFIX_LEN + 3),
            ] {
                let mut damaged = image.clone();
                damaged[record + at] ^= 0x10;
                refused(&damaged, &format!("{field} of the record at {record}"));
            }
        }

        // Each whole sector of the first two groups zeroed.
        let third_group = images[2].iter().rposition(|&b| b != 0).unwrap() + 1;
        for sector in 0..third_group / SECTOR {
            let mut damaged = image.clone();
            damaged[sector * SECTOR..(sector + 1) * SECTOR].fill(0);
            refused(&damaged, &format!("sector {sector} zeroed"));
        }
    }

    #[test]
    fn wal_refuses_a_nonzero_mismatch_in_the_final_group() {
        let (images, _) = committed_images(&[&[60], &[70, 80]]);
        let last_group = images[1].iter().rposition(|&b| b != 0).unwrap() + 1;
        for at in [0, 4, 8, 12, 20, REC_PREFIX_LEN + 3] {
            let mut damaged = images[2].clone();
            damaged[last_group + at] ^= 0x10;
            let (_dir, opened) = recover_image(&damaged);
            assert!(
                matches!(opened, Err(RaftError::Corruption(_))),
                "byte {at} of the final group's first record"
            );
        }

        // The group a record names is under the prefix checksum: the second record of the group
        // made to name itself, which the walk would accept as the start of a group, is refused.
        let second = last_group + REC_PREFIX_LEN + 22 + 70;
        let mut damaged = images[2].clone();
        assert_eq!(damaged[second..second + 4], REC_MAGIC);
        assert_eq!(
            damaged[second + 12..second + 20],
            (last_group as u64).to_le_bytes()
        );
        damaged[second + 12..second + 20].copy_from_slice(&(second as u64).to_le_bytes());
        let (_dir, opened) = recover_image(&damaged);
        assert!(matches!(opened, Err(RaftError::Corruption(_))));
    }

    #[test]
    fn wal_refuses_a_valid_record_that_names_a_group_it_cannot_belong_to() {
        let (images, _) = committed_images(&[&[60], &[70]]);
        let image = &images[2];
        let seeds = Seeds::from_salt(&image[24..32]);
        let second = images[1].iter().rposition(|&b| b != 0).unwrap() + 1;
        let end = image.iter().rposition(|&b| b != 0).unwrap() + 1;
        let body = image[second + REC_PREFIX_LEN..end].to_vec();

        for (names, refused) in [(second, false), (WAL_HEADER_LEN, false), (second - 1, true)] {
            let ctx = GroupCtx {
                seeds,
                group_start: names as u64,
            };
            let mut rewritten = image[..second].to_vec();
            push_framed_record(&mut rewritten, ctx, &body);
            rewritten.extend_from_slice(&image[end..]);
            assert_eq!(rewritten.len(), image.len());
            let (_dir, opened) = recover_image(&rewritten);
            match opened {
                Err(RaftError::Corruption(msg)) if refused => assert_eq!(
                    msg,
                    format!(
                        "raft WAL record at offset {second} names a group commit at offset {names}"
                    )
                ),
                Ok((_, rec)) if !refused => assert_eq!(rec.entries.len(), 2),
                Err(other) => panic!("names {names}: {other:?}"),
                Ok(_) => panic!("names {names}: opened"),
            }
        }
    }

    #[test]
    fn wal_keeps_reserved_space_across_reopen_and_fills_an_extent_exactly() {
        let dir = TempDir::new("reserved");
        let path = dir.0.join(WAL_FILE_NAME);
        // 32 + (24 + 22 + 4018) = 4096: the record ends where the extent does.
        let first = group_of(1, &[4018]);
        let second = group_of(2, &[10]);
        {
            let (mut wal, _) = open_small(&dir.0).unwrap();
            assert_eq!(fs::metadata(&path).unwrap().len(), 4096);
            wal.apply_persist_group(std::slice::from_ref(&first))
                .unwrap();
            assert_eq!(fs::metadata(&path).unwrap().len(), 4096);
        }
        {
            let (mut wal, rec) = open_small(&dir.0).unwrap();
            assert_eq!(rec.entries, first.entries);
            assert_eq!(fs::metadata(&path).unwrap().len(), 8192);
            wal.apply_persist_group(std::slice::from_ref(&second))
                .unwrap();
            assert_eq!(fs::metadata(&path).unwrap().len(), 8192);
        }
        // A clean shutdown leaves the reserved zeros; reopening neither cuts nor rewrites them.
        let on_disk = fs::read(&path).unwrap();
        let (mut wal, rec) = open_small(&dir.0).unwrap();
        assert_eq!(rec.entries, [first.entries, second.entries].concat());
        assert_eq!(fs::read(&path).unwrap(), on_disk);
        wal.apply_persist_group(&[group_of(3, &[5])]).unwrap();
        drop(wal);
        let (_, rec) = open_small(&dir.0).unwrap();
        assert_eq!(rec.entries.len(), 3);
    }

    #[test]
    fn wal_is_grown_in_extents_only_under_fdatasync() {
        let dir = TempDir::new("default-growth");
        let path = dir.0.join(WAL_FILE_NAME);
        let (mut wal, _) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), WAL_EXTENT);
        wal.apply_persist_group(&[group_of(1, &[200])]).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), WAL_EXTENT);

        let dir = TempDir::new("write-only-growth");
        let path = dir.0.join(WAL_FILE_NAME);
        let (mut wal, _) = RaftWal::open_and_recover(&dir.0, WalDurability::WriteOnly).unwrap();
        wal.apply_persist_group(&[group_of(1, &[200])]).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            (WAL_HEADER_LEN + REC_PREFIX_LEN + 22 + 200) as u64
        );
    }

    #[test]
    fn wal_rotation_starts_a_new_file_that_takes_appends_after_a_crash() {
        let dir = TempDir::new("rotated");
        let path = dir.0.join(WAL_FILE_NAME);
        let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);
        let hs = HardState {
            term: LeaderTerm(2),
            voted_for: Some(1),
        };
        let snap = Snapshot {
            last_included_index: 2,
            last_included_term: LeaderTerm(1),
            config: cfg,
            data: Arc::from(&b"state"[..]),
        };
        let old_salt = {
            let (mut wal, _) = open_small(&dir.0).unwrap();
            wal.apply_persist_group(&[group_of(1, &[10, 20, 30])])
                .unwrap();
            let old_salt = fs::read(&path).unwrap()[24..32].to_vec();
            wal.apply_persist_group(&[PersistRequest {
                persist_id: 9,
                hard_state: Some(hs),
                truncate_after: None,
                entries: Vec::new(),
                snapshot: Some(snap.clone()),
                snapshot_suffix: vec![make_entry(3, 1, &[0xA5; 30])],
            }])
            .unwrap();
            old_salt
        };
        // Nothing was appended after the rotation: the file is exactly its records.
        let rotated = fs::read(&path).unwrap();
        assert_ne!(rotated[24..32], old_salt[..]);
        assert_ne!(rotated[rotated.len() - 1], 0);

        let (mut wal, rec) = open_small(&dir.0).unwrap();
        assert_eq!(rec.snapshot, Some(snap));
        assert_eq!(rec.entries, vec![make_entry(3, 1, &[0xA5; 30])]);
        assert_eq!(fs::metadata(&path).unwrap().len() % 4096, 0);
        wal.apply_persist_group(&[group_of(4, &[40])]).unwrap();
        drop(wal);
        let (_, rec) = open_small(&dir.0).unwrap();
        assert_eq!(
            rec.entries.iter().map(|e| e.index).collect::<Vec<_>>(),
            [3, 4]
        );
    }

    #[test]
    fn wal_refuses_a_file_of_the_previous_version_by_name() {
        let dir = TempDir::new("old-version");
        let mut old = Vec::new();
        old.extend_from_slice(&WAL_MAGIC);
        old.extend_from_slice(&3u16.to_le_bytes());
        old.extend_from_slice(&[0u8; 18]);
        fs::write(dir.0.join(WAL_FILE_NAME), &old).unwrap();
        match RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync) {
            Err(RaftError::Corruption(msg)) => {
                assert_eq!(msg, "unsupported raft WAL version: 3");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("a version 3 WAL was opened"),
        }
    }

    #[test]
    fn wal_does_not_take_another_files_records_for_its_own() {
        // A payload in an unfinished group may hold anything, the records of another WAL
        // included. They are checksummed under that file's salt, so they prove nothing here.
        let (other, _) = committed_images(&[&[90], &[50]]);
        let foreign_start = other[1].iter().rposition(|&b| b != 0).unwrap() + 1;
        let foreign_end = other[2].iter().rposition(|&b| b != 0).unwrap() + 1;
        let foreign = &other[2][foreign_start..foreign_end];
        assert_eq!(foreign[0..4], REC_MAGIC);

        let (images, entries) = committed_images(&[&[40]]);
        let mut image = images[1].clone();
        let end = image.iter().rposition(|&b| b != 0).unwrap() + 1;
        assert_ne!(end, foreign_start);
        let at = 2 * SECTOR;
        image[at..at + foreign.len()].copy_from_slice(foreign);

        let (_dir, opened) = recover_image(&image);
        let (_, rec) = opened.unwrap();
        assert_eq!(rec.entries, entries);
    }

    /// One synced group, then a group of two entries whose first sector never reached the
    /// disk; the second entry's payload is `payload`. Returns the image and the synced entry.
    fn torn_group_with_payload(payload: &[u8], growth: WalGrowth) -> (Vec<u8>, LogEntry) {
        let dir = TempDir::new("torn-payload");
        let path = dir.0.join(WAL_FILE_NAME);
        let (mut wal, _) =
            RaftWal::open_with_growth(&dir.0, WalDurability::Fdatasync, growth).unwrap();
        let synced = group_of(1, &[40]);
        wal.apply_persist_group(std::slice::from_ref(&synced))
            .unwrap();
        let end = fs::read(&path)
            .unwrap()
            .iter()
            .rposition(|&b| b != 0)
            .unwrap()
            + 1;
        let mut torn = group_of(2, &[2 * SECTOR]);
        torn.entries.push(make_entry(3, 1, payload));
        wal.apply_persist_group(&[torn]).unwrap();
        let mut image = fs::read(&path).unwrap();
        let first_sector = end.next_multiple_of(SECTOR);
        image[end..first_sector + SECTOR].fill(0);
        (image, synced.entries[0].clone())
    }

    /// A prefix as someone who knows the format and not the file's salt can make it: the prefix
    /// checksum is the plain CRC-32 of the 20 bytes before it.
    fn record_like(body_len: u32, group_start: u64) -> [u8; REC_PREFIX_LEN] {
        let mut prefix = [0u8; REC_PREFIX_LEN];
        prefix[0..4].copy_from_slice(&REC_MAGIC);
        prefix[4..8].copy_from_slice(&body_len.to_le_bytes());
        prefix[12..20].copy_from_slice(&group_start.to_le_bytes());
        let crc = crc32_ieee(&prefix[..20]);
        prefix[20..24].copy_from_slice(&crc.to_le_bytes());
        prefix
    }

    #[test]
    fn wal_torn_tail_recovers_whatever_a_payload_holds() {
        let fits = record_like(900_000, 0);
        let past_the_end = record_like(33_000_000, 0);
        // Magic and length only, back to back: each one's group field is the next one's bytes.
        let bare = |body_len: u32| [&REC_MAGIC[..], &body_len.to_le_bytes()[..]].concat();
        let payloads: [Vec<u8>; 7] = [
            vec![0xA5; 40],
            bare(900_000).repeat(5),
            bare(33_000_000).repeat(5),
            fits.repeat(5),
            past_the_end.repeat(5),
            fits.repeat(2_000),
            REC_MAGIC.repeat(10_000),
        ];
        for growth in [WalGrowth::DEFAULT, SMALL_EXTENT] {
            for (i, payload) in payloads.iter().enumerate() {
                let (image, synced) = torn_group_with_payload(payload, growth);
                let dir = TempDir::new("torn-payload-open");
                fs::write(dir.0.join(WAL_FILE_NAME), &image).unwrap();
                let begun = std::time::Instant::now();
                let (_, rec) = RaftWal::open_with_growth(&dir.0, WalDurability::Fdatasync, growth)
                    .unwrap_or_else(|e| panic!("payload {i}: {e:?}"));
                assert_eq!(rec.entries, [synced], "payload {i}");
                assert!(begun.elapsed() < std::time::Duration::from_secs(20));
            }
        }
    }

    /// One synced group, then a torn group whose surviving sectors are packed with prefixes that
    /// each claim a large body inside the file and name an offset a later group could start at.
    /// Their checksums are right for the format but not under this file's salt. Read behind
    /// each, it is about 3.4 GiB.
    fn tail_packed_with_forged_prefixes() -> (Vec<u8>, Vec<LogEntry>) {
        let (images, entries) = committed_images(&[&[40]]);
        let mut image = images[1].clone();
        let end = image.iter().rposition(|&b| b != 0).unwrap() + 1;
        image.resize(1 << 20, 0);
        let start = end.next_multiple_of(SECTOR) + SECTOR;
        let fake = record_like(900_000, start as u64);
        for at in (start..100_000).step_by(REC_PREFIX_LEN) {
            image[at..at + REC_PREFIX_LEN].copy_from_slice(&fake);
        }
        (image, entries)
    }

    #[test]
    fn wal_tail_scan_reads_no_body_behind_a_prefix_this_file_did_not_write() {
        // No forged prefix verifies, so no body is checksummed: the tail is read once and the
        // log opens.
        let (image, entries) = tail_packed_with_forged_prefixes();
        let begun = std::time::Instant::now();
        let (_dir, opened) = recover_image(&image);
        assert_eq!(opened.unwrap().1.entries, entries);
        assert!(begun.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn wal_finds_a_later_group_behind_prefixes_this_file_did_not_write() {
        // The same tail with one record of a later group that this file's writer wrote, at an
        // offset on no boundary: the forged prefixes before it do not hide it.
        let (mut image, _) = tail_packed_with_forged_prefixes();
        let later = 200_151;
        let ctx = GroupCtx {
            seeds: Seeds::from_salt(&image[24..32]),
            group_start: later as u64,
        };
        let mut record = Vec::new();
        encode_truncate_record(&mut record, ctx, 1);
        image[later..later + record.len()].copy_from_slice(&record);
        let (_dir, opened) = recover_image(&image);
        match opened {
            Err(RaftError::Corruption(msg)) => {
                assert!(msg.contains("offset 200151 was written after it"), "{msg}");
            }
            Err(other) => panic!("{other:?}"),
            Ok((_, rec)) => panic!("opened with {} entries", rec.entries.len()),
        }
    }

    #[test]
    fn wal_does_not_take_a_later_prefix_without_its_body_as_evidence() {
        // The record of the test above with its body lost: the prefix still verifies under the
        // file's salt, and the tail is cut as a torn one all the same.
        let (mut image, entries) = tail_packed_with_forged_prefixes();
        let later = 200_151;
        let ctx = GroupCtx {
            seeds: Seeds::from_salt(&image[24..32]),
            group_start: later as u64,
        };
        let mut record = Vec::new();
        encode_truncate_record(&mut record, ctx, 1);
        image[later..later + REC_PREFIX_LEN].copy_from_slice(&record[..REC_PREFIX_LEN]);
        assert!(written_prefix(&image, later, ctx.seeds).is_some());
        let (_dir, opened) = recover_image(&image);
        assert_eq!(opened.unwrap().1.entries, entries);
    }

    /// The orchestrator's fixture from the review of #2025: the ordinary writer, one synced
    /// group, then a group whose first sector is lost, with record-shaped bytes that name
    /// offset 512 in the last entry's payload.
    #[test]
    fn recover_real_torn_group_with_embedded_range_headers() {
        for candidates in [0usize, 4, 5, 8] {
            let dir = TempDir::new("embedded-range-headers");
            let path = dir.0.join(WAL_FILE_NAME);
            let (mut wal, _) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync).unwrap();
            let synced = group_of(1, &[40]);
            let expected = synced.entries.clone();
            wal.apply_persist_group(&[synced]).unwrap();
            let before = fs::read(&path).unwrap();
            let mut next = group_of(2, &[900, 200]);
            let header = record_like(900_000, 512);
            let (chunks, _) = next.entries[1].payload.as_chunks_mut::<REC_PREFIX_LEN>();
            for bytes in chunks.iter_mut().take(candidates) {
                *bytes = header;
            }
            wal.apply_persist_group(&[next]).unwrap();
            drop(wal);
            let mut after = fs::read(&path).unwrap();
            assert_eq!(before.len(), WAL_EXTENT as usize);
            assert_eq!(before.len(), after.len());
            after[..SECTOR].copy_from_slice(&before[..SECTOR]);
            fs::write(&path, after).unwrap();
            let (_, recovered) = RaftWal::open_and_recover(&dir.0, WalDurability::Fdatasync)
                .unwrap_or_else(|e| panic!("{candidates} embedded headers: {e:?}"));
            assert_eq!(recovered.entries, expected);
        }
    }

    #[test]
    fn wal_refuses_version_2_wal_and_snapshot_at_open_naming_version_found() {
        assert_eq!(WAL_VERSION, 4);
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
                assert_eq!(msg, "unsupported raft WAL version: 2");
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
                assert_eq!(msg, "unsupported raft snapshot version: 2");
            }
            other => panic!("expected RaftError::Corruption for v2 snapshot, got {other:?}"),
        }

        // 3. RaftNode::spawn surfaces both refusals as startup errors rather than empty state.
        use crate::raft::node::{BoundRaftNode, NoopStateMachine, RaftConfig, RaftNode};
        for (dir, expected) in [
            (&wal_dir.0, "unsupported raft WAL version: 2"),
            (&snap_dir.0, "unsupported raft snapshot version: 2"),
        ] {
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
                RaftError::Corruption(msg) => assert_eq!(msg, expected),
                other => panic!("expected RaftError::Corruption on spawn, got {other:?}"),
            }
        }
    }
}
