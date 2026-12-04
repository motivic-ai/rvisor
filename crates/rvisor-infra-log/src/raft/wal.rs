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

use rvisor_protocol::magic::{RAFT_SNAPSHOT_MAGIC as SNAP_MAGIC, RAFT_WAL_MAGIC as WAL_MAGIC};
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
#[path = "wal_test.rs"]
mod tests;
