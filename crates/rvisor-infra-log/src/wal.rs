//! Durable write-ahead log (WAL) and crash-safe atomic snapshot storage.
//!
//! Layout inside a shard's state directory:
//! - `snapshot.bin`: atomic compacted state snapshot (`RVSS` magic + CRC-32).
//! - `wal.log`: append-only framed records (`RVWL` magic + per-record CRC-32).
//!
//! Compaction writes `snapshot.bin.tmp`, syncs it, atomically renames it over
//! `snapshot.bin`, fsyncs the directory, then atomically rotates `wal.log`.
//! If a crash occurs between snapshot rename and WAL rotation, replay skips any
//! WAL record with `log_index <= snapshot_log_index`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{
    BlobId, Digest, ExitRecord, JobCreateRequest, JobId, LeaderTerm, PlacementRecord, ShardId,
    TenantId,
};

use crate::error::LogError;
use crate::util::crc32;

pub(crate) const WAL_FILE_NAME: &str = "wal.log";
pub(crate) const WAL_TMP_NAME: &str = "wal.log.tmp";
pub(crate) const SNAPSHOT_FILE_NAME: &str = "snapshot.bin";
pub(crate) const SNAPSHOT_TMP_NAME: &str = "snapshot.bin.tmp";

pub(crate) const WAL_MAGIC: [u8; 4] = *b"RVWL";
/// Version 2 carries v2 fixed-layout log records (256-byte `JobCreateRequest`); version 1 is refused.
pub(crate) const WAL_FORMAT_VERSION: u16 = 2;
pub(crate) const WAL_HEADER_LEN: usize = 16; // magic[4] + version[2] + shard_id[2] + initial_leader_term[8]

pub(crate) const SNAPSHOT_MAGIC: [u8; 4] = *b"RVSS";
/// Version 3 carries v2 fixed-layout log records (256-byte `JobCreateRequest`); versions 1 and 2 are refused.
pub(crate) const SNAPSHOT_FORMAT_VERSION: u16 = 3;

const WAL_KIND_CREATE: u8 = 1;
const WAL_KIND_PLACEMENT: u8 = 2;
const WAL_KIND_EXIT: u8 = 3;
const WAL_KIND_TERM_ADVANCE: u8 = 4;
const WAL_KIND_MANIFEST_OWNER: u8 = 5;
const WAL_KIND_REMOVE_MANIFEST_OWNER: u8 = 6;

const WAL_FRAME_PREFIX_LEN: usize = 8; // body_len (u32) + crc32 (u32)
const WAL_BODY_HEADER_LEN: usize = 12; // log_index (u64) + kind (u8) + reserved ([u8; 3])
const MAX_WAL_BODY_LEN: usize = 4096;
const MAX_WAL_CREATE_FRAME_LEN: usize =
    WAL_FRAME_PREFIX_LEN + WAL_BODY_HEADER_LEN + JobId::WIRE_LEN + JobCreateRequest::WIRE_LEN;
const STACK_FRAME_CAP: usize = 320;
const _: () = assert!(STACK_FRAME_CAP >= MAX_WAL_CREATE_FRAME_LEN);

/// Durability policy for file-backed WAL appends.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum SyncMode {
    /// Write and `fdatasync` (`File::sync_data`) on every single appended record.
    #[default]
    Always,
    /// Buffer records in userspace; callers flush or `sync()` per batch (group commit).
    Buffered,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WalPayload {
    Create {
        assigned_job_id: JobId,
        request: JobCreateRequest,
    },
    Placement(PlacementRecord),
    Exit {
        record: ExitRecord,
        result: Option<BlobId>,
    },
    TermAdvance(LeaderTerm),
    /// Records the job and tenant that own a snapshot manifest.
    ManifestOwner {
        tenant_id: TenantId,
        manifest: Digest,
        job_id: JobId,
        capture_incarnation: u64,
    },
    /// Kind 6. Removes `(tenant_id, manifest)` from `manifest_owners` and clears `last_snapshot`
    /// on any job of `tenant_id` pointing at `manifest`.
    RemoveManifestOwner {
        tenant_id: TenantId,
        manifest: Digest,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WalRecord {
    pub log_index: u64,
    pub payload: WalPayload,
}

pub(crate) struct LoadedState {
    pub snapshot_bytes: Option<Vec<u8>>,
    pub wal_initial_term: LeaderTerm,
    pub wal_records: Vec<WalRecord>,
    pub storage: WalStorage,
}

pub(crate) trait WalSink {
    fn sink_write_all(&mut self, buf: &[u8]) -> std::io::Result<()>;
    fn sink_sync_data(&mut self) -> std::io::Result<()>;
    fn sink_set_len(&mut self, size: u64) -> std::io::Result<()>;
    fn sink_seek(&mut self, pos: SeekFrom) -> std::io::Result<u64>;
}

impl WalSink for File {
    #[inline]
    fn sink_write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        Write::write_all(self, buf)
    }

    #[inline]
    fn sink_sync_data(&mut self) -> std::io::Result<()> {
        File::sync_data(self)
    }

    #[inline]
    fn sink_set_len(&mut self, size: u64) -> std::io::Result<()> {
        File::set_len(self, size)
    }

    #[inline]
    fn sink_seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        Seek::seek(self, pos)
    }
}

#[cfg(test)]
pub(crate) type SyncHook = Arc<dyn Fn() -> std::io::Result<()> + Send + Sync>;

pub(crate) struct WalStorage<F: WalSink = File> {
    dir: PathBuf,
    shard_id: ShardId,
    sync_mode: SyncMode,
    buf_threshold: usize,
    buf: Vec<u8>,
    file: F,
    committed_file_len: u64,
    /// Set after a rollback failure, a post-rename rotate failure, or a leader
    /// panic while a write may have reached the WAL; cleared only on reopen.
    /// A complete, checksum-valid frame whose sync failed and whose truncate
    /// failed is replayed at reopen, which is indistinguishable from a crash
    /// just after a successful sync; callers tolerate it because creates
    /// deduplicate by request id and placements and exits are fenced by epoch.
    poisoned: bool,
    sync_count: Arc<AtomicU64>,
    diagnostic_sink: Option<Arc<std::sync::Mutex<Option<crate::util::SlowWriteSink>>>>,
    #[cfg(test)]
    sync_hook: Option<SyncHook>,
    #[cfg(test)]
    post_wal_rename_hook: Option<SyncHook>,
}

impl WalStorage<File> {
    pub(crate) fn open_and_load(
        dir: PathBuf,
        shard_id: ShardId,
        initial_leader_term: LeaderTerm,
        sync_mode: SyncMode,
        wal_buffer_bytes: usize,
    ) -> Result<LoadedState, LogError> {
        fs::create_dir_all(&dir)?;

        // Clean up any leftover temp files from an interrupted compaction.
        let snap_tmp = dir.join(SNAPSHOT_TMP_NAME);
        if snap_tmp.exists() {
            let _ = fs::remove_file(&snap_tmp);
        }
        let wal_tmp = dir.join(WAL_TMP_NAME);
        if wal_tmp.exists() {
            let _ = fs::remove_file(&wal_tmp);
        }

        let snap_path = dir.join(SNAPSHOT_FILE_NAME);
        let snapshot_bytes = if snap_path.is_file() {
            Some(fs::read(&snap_path)?)
        } else {
            None
        };

        let wal_path = dir.join(WAL_FILE_NAME);
        let (file, wal_initial_term, wal_records, committed_file_len) = if wal_path.is_file() {
            load_existing_wal(&wal_path, shard_id, initial_leader_term)?
        } else {
            let f = create_fresh_wal(&wal_path, shard_id, initial_leader_term)?;
            sync_dir(&dir)?;
            (f, initial_leader_term, Vec::new(), WAL_HEADER_LEN as u64)
        };

        let buf_threshold = wal_buffer_bytes.max(STACK_FRAME_CAP);
        let buf_cap = match sync_mode {
            SyncMode::Always => 0,
            SyncMode::Buffered => buf_threshold,
        };

        Ok(LoadedState {
            snapshot_bytes,
            wal_initial_term,
            wal_records,
            storage: Self {
                dir,
                shard_id,
                sync_mode,
                buf_threshold,
                buf: Vec::with_capacity(buf_cap),
                file,
                committed_file_len,
                poisoned: false,
                sync_count: Arc::new(AtomicU64::new(0)),
                diagnostic_sink: None,
                #[cfg(test)]
                sync_hook: None,
                #[cfg(test)]
                post_wal_rename_hook: None,
            },
        })
    }

    /// Atomically replace `snapshot.bin` and rotate `wal.log` to a fresh empty WAL.
    pub(crate) fn write_snapshot_and_rotate(
        &mut self,
        snapshot_bytes: &[u8],
        leader_term: LeaderTerm,
    ) -> Result<(), LogError> {
        self.check_poisoned()?;
        let snap_tmp = self.dir.join(SNAPSHOT_TMP_NAME);
        let snap_path = self.dir.join(SNAPSHOT_FILE_NAME);
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&snap_tmp)?;
            f.write_all(snapshot_bytes)?;
            f.sync_all()?;
        }
        fs::rename(&snap_tmp, &snap_path)?;
        sync_dir(&self.dir)?;

        // Snapshot is now durable; rotate WAL atomically.
        let wal_tmp = self.dir.join(WAL_TMP_NAME);
        let wal_path = self.dir.join(WAL_FILE_NAME);
        {
            let f = create_fresh_wal(&wal_tmp, self.shard_id, leader_term)?;
            drop(f);
        }
        fs::rename(&wal_tmp, &wal_path)?;

        // Old `wal.log` is now unlinked while `self.file` still points at it.
        // Any error from here on must poison storage so later writes cannot be
        // acknowledged into the unlinked inode.
        let rotate_tail = (|| -> Result<(File, u64), LogError> {
            #[cfg(test)]
            if let Some(hook) = self.post_wal_rename_hook.as_ref() {
                hook()?;
            }
            sync_dir(&self.dir)?;
            let mut new_file = OpenOptions::new().read(true).write(true).open(&wal_path)?;
            let new_len = new_file.seek(SeekFrom::End(0))?;
            Ok((new_file, new_len))
        })();

        let (new_file, new_len) = match rotate_tail {
            Ok(v) => v,
            Err(err) => {
                self.poison("WAL rotate failed after rename");
                return Err(err);
            }
        };
        self.file = new_file;
        self.committed_file_len = new_len;
        self.buf.clear();
        Ok(())
    }
}

impl<F: WalSink> WalStorage<F> {
    pub(crate) fn sync_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.sync_count)
    }

    #[cfg(test)]
    pub(crate) fn set_sync_hook(&mut self, hook: Option<SyncHook>) {
        self.sync_hook = hook;
    }

    #[cfg(test)]
    pub(crate) fn set_post_wal_rename_hook(&mut self, hook: Option<SyncHook>) {
        self.post_wal_rename_hook = hook;
    }

    fn sync_data_file(&mut self) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(hook) = self.sync_hook.as_ref() {
            hook()?;
        }
        self.file.sink_sync_data()?;
        self.sync_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn set_diagnostic_sink(
        &mut self,
        sink: Arc<std::sync::Mutex<Option<crate::util::SlowWriteSink>>>,
    ) {
        self.diagnostic_sink = Some(sink);
    }

    pub(crate) fn poison(&mut self, reason: &str) {
        if !self.poisoned {
            self.poisoned = true;
            let line = format!(
                "rvisor-infra-log: shard {} WAL poisoned ({reason}); writes refused until reopen/restart",
                self.shard_id
            );
            let sink = self
                .diagnostic_sink
                .as_ref()
                .and_then(|slot| slot.lock().unwrap_or_else(|p| p.into_inner()).clone());
            match sink {
                Some(sink) => sink(&line),
                None => eprintln!("{line}"),
            }
        }
    }

    pub(crate) fn check_poisoned(&self) -> Result<(), LogError> {
        if self.poisoned {
            return Err(LogError::Io(std::io::Error::other(
                "WAL is poisoned; reopen required",
            )));
        }
        Ok(())
    }

    fn rollback_to_committed(&mut self) -> std::io::Result<()> {
        if let Err(err) = self
            .file
            .sink_set_len(self.committed_file_len)
            .and_then(|()| {
                self.file
                    .sink_seek(SeekFrom::Start(self.committed_file_len))
                    .map(|_| ())
            })
        {
            self.poison("WAL rollback failed");
            return Err(err);
        }
        Ok(())
    }

    fn fail_with_rollback(&mut self, err: std::io::Error) -> LogError {
        if let Err(rollback_err) = self.rollback_to_committed() {
            return LogError::Io(std::io::Error::new(
                err.kind(),
                format!("{err}; WAL rollback failed and WAL is poisoned: {rollback_err}"),
            ));
        }
        LogError::Io(err)
    }

    fn append_encoded(&mut self, bytes: &[u8]) -> Result<(), LogError> {
        self.check_poisoned()?;
        match self.sync_mode {
            SyncMode::Always => {
                if !self.buf.is_empty() {
                    self.flush()?;
                }
                if let Err(err) = self
                    .file
                    .sink_write_all(bytes)
                    .and_then(|()| self.sync_data_file())
                {
                    return Err(self.fail_with_rollback(err));
                }
                self.committed_file_len += bytes.len() as u64;
            }
            SyncMode::Buffered => {
                if self.buf.len() + bytes.len() >= self.buf_threshold {
                    // Flush existing committed frames BEFORE buffering or writing the new
                    // bytes so an I/O error never leaves an uncommitted prefix in `self.buf`.
                    if !self.buf.is_empty() {
                        self.flush()?;
                    }
                    if bytes.len() >= self.buf_threshold {
                        if let Err(err) = self.file.sink_write_all(bytes) {
                            return Err(self.fail_with_rollback(err));
                        }
                        self.committed_file_len += bytes.len() as u64;
                        return Ok(());
                    }
                }
                self.buf.extend_from_slice(bytes);
            }
        }
        Ok(())
    }

    pub(crate) fn append(&mut self, record: &WalRecord) -> Result<(), LogError> {
        self.check_poisoned()?;
        let mut frame = [0u8; STACK_FRAME_CAP];
        let len = encode_wal_frame(record, &mut frame)?;
        self.append_encoded(&frame[..len])
    }

    /// Append a batch of records atomically as one encoded slice (with a single
    /// `fdatasync` under [`SyncMode::Always`]). On any write or sync error, rolls back
    /// the entire batch so neither a buffered nor a written prefix survives.
    pub(crate) fn append_batch(&mut self, records: &[WalRecord]) -> Result<(), LogError> {
        self.check_poisoned()?;
        if records.is_empty() {
            return Ok(());
        }
        if records.len() == 1 {
            return self.append(&records[0]);
        }
        let mut encoded = Vec::with_capacity(records.len() * 128);
        let mut frame = [0u8; STACK_FRAME_CAP];
        for record in records {
            let len = encode_wal_frame(record, &mut frame)?;
            encoded.extend_from_slice(&frame[..len]);
        }
        self.append_encoded(&encoded)
    }

    pub(crate) fn flush(&mut self) -> Result<(), LogError> {
        self.check_poisoned()?;
        if !self.buf.is_empty() {
            if let Err(err) = self.file.sink_write_all(&self.buf) {
                return Err(self.fail_with_rollback(err));
            }
            self.committed_file_len += self.buf.len() as u64;
            self.buf.clear();
        }
        Ok(())
    }

    pub(crate) fn sync(&mut self) -> Result<(), LogError> {
        self.check_poisoned()?;
        if !self.buf.is_empty() {
            if let Err(err) = self
                .file
                .sink_write_all(&self.buf)
                .and_then(|()| self.sync_data_file())
            {
                return Err(self.fail_with_rollback(err));
            }
            self.committed_file_len += self.buf.len() as u64;
            self.buf.clear();
        } else if let Err(err) = self.sync_data_file() {
            return Err(LogError::Io(err));
        }
        Ok(())
    }
}

impl<F: WalSink> Drop for WalStorage<F> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

fn wal_header_bytes(shard_id: ShardId, initial_leader_term: LeaderTerm) -> [u8; WAL_HEADER_LEN] {
    let mut hdr = [0u8; WAL_HEADER_LEN];
    hdr[0..4].copy_from_slice(&WAL_MAGIC);
    hdr[4..6].copy_from_slice(&WAL_FORMAT_VERSION.to_le_bytes());
    hdr[6..8].copy_from_slice(&shard_id.to_le_bytes());
    hdr[8..16].copy_from_slice(&initial_leader_term.0.to_le_bytes());
    hdr
}

fn create_fresh_wal(
    path: &Path,
    shard_id: ShardId,
    initial_leader_term: LeaderTerm,
) -> Result<File, LogError> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(&wal_header_bytes(shard_id, initial_leader_term))?;
    file.sync_all()?;
    Ok(file)
}

fn load_existing_wal(
    path: &Path,
    expected_shard: ShardId,
    fallback_term: LeaderTerm,
) -> Result<(File, LeaderTerm, Vec<WalRecord>, u64), LogError> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;

    if bytes.is_empty() {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&wal_header_bytes(expected_shard, fallback_term))?;
        file.sync_all()?;
        return Ok((file, fallback_term, Vec::new(), WAL_HEADER_LEN as u64));
    }

    if bytes.len() < WAL_HEADER_LEN {
        return Err(LogError::Corruption(format!(
            "WAL header truncated: {} bytes",
            bytes.len()
        )));
    }
    if bytes[0..4] != WAL_MAGIC {
        return Err(LogError::Corruption(format!(
            "invalid WAL magic: {:?}",
            &bytes[0..4]
        )));
    }
    let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
    if version != WAL_FORMAT_VERSION {
        return Err(LogError::Corruption(format!(
            "unsupported WAL format version: {version}"
        )));
    }
    let file_shard = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
    if file_shard != expected_shard {
        return Err(LogError::WrongShard {
            expected: expected_shard,
            got: file_shard,
        });
    }
    let initial_term = LeaderTerm(u64::from_le_bytes(bytes[8..16].try_into().unwrap()));

    let mut records = Vec::new();
    let mut offset = WAL_HEADER_LEN;
    let mut truncated_tail = false;

    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        if remaining < WAL_FRAME_PREFIX_LEN {
            // Torn header at tail from crash mid-write.
            truncated_tail = true;
            break;
        }
        let body_len = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let expected_crc = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());

        if !(WAL_BODY_HEADER_LEN..=MAX_WAL_BODY_LEN).contains(&body_len) {
            return Err(LogError::Corruption(format!(
                "invalid WAL frame length {body_len} at offset {offset}"
            )));
        }

        let frame_end = offset
            .checked_add(WAL_FRAME_PREFIX_LEN)
            .and_then(|v| v.checked_add(body_len))
            .ok_or_else(|| LogError::Corruption("WAL frame offset overflow".into()))?;
        if frame_end > bytes.len() {
            // Torn payload at tail from crash mid-write.
            truncated_tail = true;
            break;
        }

        let body = &bytes[offset + WAL_FRAME_PREFIX_LEN..frame_end];
        let actual_crc = crc32(body);
        if actual_crc != expected_crc {
            return Err(LogError::Corruption(format!(
                "WAL CRC mismatch at offset {offset}: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        let record = decode_wal_body(body)?;
        records.push(record);
        offset = frame_end;
    }

    let valid_len = offset as u64;
    if truncated_tail {
        file.set_len(valid_len)?;
        file.sync_all()?;
    }
    file.seek(SeekFrom::Start(valid_len))?;
    Ok((file, initial_term, records, valid_len))
}

fn encode_wal_frame(
    record: &WalRecord,
    out: &mut [u8; STACK_FRAME_CAP],
) -> Result<usize, LogError> {
    let body_start = WAL_FRAME_PREFIX_LEN;
    out[body_start..body_start + 8].copy_from_slice(&record.log_index.to_le_bytes());
    out[body_start + 9..body_start + 12].fill(0);

    let payload_start = body_start + WAL_BODY_HEADER_LEN;
    let payload_len = match &record.payload {
        WalPayload::Create {
            assigned_job_id,
            request,
        } => {
            out[body_start + 8] = WAL_KIND_CREATE;
            let req_bytes = request.encode()?;
            out[payload_start..payload_start + JobId::WIRE_LEN]
                .copy_from_slice(&assigned_job_id.to_le_bytes());
            out[payload_start + JobId::WIRE_LEN
                ..payload_start + JobId::WIRE_LEN + JobCreateRequest::WIRE_LEN]
                .copy_from_slice(&req_bytes);
            JobId::WIRE_LEN + JobCreateRequest::WIRE_LEN
        }
        WalPayload::Placement(p) => {
            out[body_start + 8] = WAL_KIND_PLACEMENT;
            let p_bytes = p.encode()?;
            out[payload_start..payload_start + PlacementRecord::WIRE_LEN].copy_from_slice(&p_bytes);
            PlacementRecord::WIRE_LEN
        }
        WalPayload::Exit { record, result } => {
            out[body_start + 8] = WAL_KIND_EXIT;
            let e_bytes = record.encode()?;
            out[payload_start..payload_start + ExitRecord::WIRE_LEN].copy_from_slice(&e_bytes);
            match result {
                None => {
                    out[payload_start + ExitRecord::WIRE_LEN] = 0;
                    ExitRecord::WIRE_LEN + 1
                }
                Some(blob) => {
                    out[payload_start + ExitRecord::WIRE_LEN] = 1;
                    out[payload_start + ExitRecord::WIRE_LEN + 1
                        ..payload_start + ExitRecord::WIRE_LEN + 1 + BlobId::WIRE_LEN]
                        .copy_from_slice(&blob.to_bytes());
                    ExitRecord::WIRE_LEN + 1 + BlobId::WIRE_LEN
                }
            }
        }
        WalPayload::TermAdvance(term) => {
            out[body_start + 8] = WAL_KIND_TERM_ADVANCE;
            out[payload_start..payload_start + 8].copy_from_slice(&term.0.to_le_bytes());
            8
        }
        WalPayload::ManifestOwner {
            tenant_id,
            manifest,
            job_id,
            capture_incarnation,
        } => {
            out[body_start + 8] = WAL_KIND_MANIFEST_OWNER;
            out[payload_start..payload_start + 8].copy_from_slice(&tenant_id.to_le_bytes());
            out[payload_start + 8..payload_start + 40].copy_from_slice(manifest);
            out[payload_start + 40..payload_start + 40 + JobId::WIRE_LEN]
                .copy_from_slice(&job_id.to_le_bytes());
            let end = payload_start + 40 + JobId::WIRE_LEN;
            out[end..end + 8].copy_from_slice(&capture_incarnation.to_le_bytes());
            48 + JobId::WIRE_LEN
        }
        WalPayload::RemoveManifestOwner {
            tenant_id,
            manifest,
        } => {
            out[body_start + 8] = WAL_KIND_REMOVE_MANIFEST_OWNER;
            out[payload_start..payload_start + 8].copy_from_slice(&tenant_id.to_le_bytes());
            out[payload_start + 8..payload_start + 40].copy_from_slice(manifest);
            40
        }
    };

    let body_len = WAL_BODY_HEADER_LEN + payload_len;
    let crc = crc32(&out[body_start..body_start + body_len]);
    out[0..4].copy_from_slice(&(body_len as u32).to_le_bytes());
    out[4..8].copy_from_slice(&crc.to_le_bytes());
    Ok(WAL_FRAME_PREFIX_LEN + body_len)
}

fn decode_wal_body(body: &[u8]) -> Result<WalRecord, LogError> {
    if body.len() < WAL_BODY_HEADER_LEN {
        return Err(LogError::Corruption("WAL body shorter than header".into()));
    }
    let log_index = u64::from_le_bytes(body[0..8].try_into().unwrap());
    if log_index == 0 {
        return Err(LogError::Corruption(
            "WAL record has invalid log_index 0".into(),
        ));
    }
    let kind = body[8];
    if body[9..12] != [0, 0, 0] {
        return Err(LogError::Corruption(
            "non-zero reserved bytes in WAL body header".into(),
        ));
    }
    let payload_bytes = &body[WAL_BODY_HEADER_LEN..];
    let payload = match kind {
        WAL_KIND_CREATE => {
            let expected = JobId::WIRE_LEN + JobCreateRequest::WIRE_LEN;
            if payload_bytes.len() != expected {
                return Err(LogError::Corruption(format!(
                    "WAL create payload length mismatch: expected {expected}, got {}",
                    payload_bytes.len()
                )));
            }
            let assigned_job_id =
                JobId::from_le_bytes(payload_bytes[0..JobId::WIRE_LEN].try_into().unwrap());
            let request = JobCreateRequest::decode(&payload_bytes[JobId::WIRE_LEN..])?;
            WalPayload::Create {
                assigned_job_id,
                request,
            }
        }
        WAL_KIND_PLACEMENT => {
            if payload_bytes.len() != PlacementRecord::WIRE_LEN {
                return Err(LogError::Corruption(format!(
                    "WAL placement payload length mismatch: got {}",
                    payload_bytes.len()
                )));
            }
            WalPayload::Placement(PlacementRecord::decode(payload_bytes)?)
        }
        WAL_KIND_EXIT => {
            if payload_bytes.len() < ExitRecord::WIRE_LEN + 1 {
                return Err(LogError::Corruption(format!(
                    "WAL exit payload too short: got {}",
                    payload_bytes.len()
                )));
            }
            let record = ExitRecord::decode(&payload_bytes[..ExitRecord::WIRE_LEN])?;
            let result = match payload_bytes[ExitRecord::WIRE_LEN] {
                0 => {
                    if payload_bytes.len() != ExitRecord::WIRE_LEN + 1 {
                        return Err(LogError::Corruption(format!(
                            "WAL exit payload length mismatch: expected {}, got {}",
                            ExitRecord::WIRE_LEN + 1,
                            payload_bytes.len()
                        )));
                    }
                    None
                }
                1 => {
                    let expected = ExitRecord::WIRE_LEN + 1 + BlobId::WIRE_LEN;
                    if payload_bytes.len() != expected {
                        return Err(LogError::Corruption(format!(
                            "WAL exit payload length mismatch: expected {expected}, got {}",
                            payload_bytes.len()
                        )));
                    }
                    Some(BlobId::from_bytes(
                        payload_bytes[ExitRecord::WIRE_LEN + 1..expected]
                            .try_into()
                            .unwrap(),
                    ))
                }
                v => {
                    return Err(LogError::Corruption(format!(
                        "WAL exit invalid result presence byte: {v}"
                    )));
                }
            };
            WalPayload::Exit { record, result }
        }
        WAL_KIND_TERM_ADVANCE => {
            if payload_bytes.len() != 8 {
                return Err(LogError::Corruption(format!(
                    "WAL term advance payload length mismatch: got {}",
                    payload_bytes.len()
                )));
            }
            let term = LeaderTerm(u64::from_le_bytes(payload_bytes[0..8].try_into().unwrap()));
            WalPayload::TermAdvance(term)
        }
        WAL_KIND_MANIFEST_OWNER => {
            if payload_bytes.len() != 48 + JobId::WIRE_LEN {
                return Err(LogError::Corruption(format!(
                    "WAL manifest owner payload length mismatch: got {}",
                    payload_bytes.len()
                )));
            }
            WalPayload::ManifestOwner {
                tenant_id: u64::from_le_bytes(payload_bytes[..8].try_into().unwrap()),
                manifest: payload_bytes[8..40].try_into().unwrap(),
                job_id: JobId::from_le_bytes(
                    payload_bytes[40..40 + JobId::WIRE_LEN].try_into().unwrap(),
                ),
                capture_incarnation: u64::from_le_bytes(
                    payload_bytes[40 + JobId::WIRE_LEN..].try_into().unwrap(),
                ),
            }
        }
        WAL_KIND_REMOVE_MANIFEST_OWNER => {
            if payload_bytes.len() != 40 {
                return Err(LogError::Corruption(format!(
                    "WAL remove manifest owner payload length mismatch: got {}",
                    payload_bytes.len()
                )));
            }
            WalPayload::RemoveManifestOwner {
                tenant_id: u64::from_le_bytes(payload_bytes[0..8].try_into().unwrap()),
                manifest: payload_bytes[8..40].try_into().unwrap(),
            }
        }
        other => {
            return Err(LogError::Corruption(format!(
                "unknown WAL record kind: {other}"
            )));
        }
    };

    Ok(WalRecord { log_index, payload })
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), LogError> {
    let f = File::open(dir)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<(), LogError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct FaultFile {
        file: File,
        fail_write_after_bytes: Option<usize>,
        fail_write_after_total_bytes: Option<usize>,
        fail_sync: bool,
        fail_set_len: bool,
        fail_seek: bool,
        set_len_calls: usize,
        seek_calls: usize,
    }

    impl FaultFile {
        fn new(file: File) -> Self {
            Self {
                file,
                fail_write_after_bytes: None,
                fail_write_after_total_bytes: None,
                fail_sync: false,
                fail_set_len: false,
                fail_seek: false,
                set_len_calls: 0,
                seek_calls: 0,
            }
        }
    }

    impl WalSink for FaultFile {
        fn sink_write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
            if let Some(remaining) = self.fail_write_after_total_bytes.as_mut() {
                if buf.len() > *remaining {
                    let to_write = *remaining;
                    *remaining = 0;
                    if to_write > 0 {
                        Write::write_all(&mut self.file, &buf[..to_write])?;
                    }
                    return Err(std::io::Error::other("injected write_all failure"));
                }
                *remaining -= buf.len();
                return Write::write_all(&mut self.file, buf);
            }
            if let Some(prefix_len) = self.fail_write_after_bytes {
                let to_write = prefix_len.min(buf.len());
                if to_write > 0 {
                    Write::write_all(&mut self.file, &buf[..to_write])?;
                }
                return Err(std::io::Error::other("injected write_all failure"));
            }
            Write::write_all(&mut self.file, buf)
        }

        fn sink_sync_data(&mut self) -> std::io::Result<()> {
            if self.fail_sync {
                return Err(std::io::Error::other("injected sync_data failure"));
            }
            self.file.sync_data()
        }

        fn sink_set_len(&mut self, size: u64) -> std::io::Result<()> {
            self.set_len_calls += 1;
            if self.fail_set_len {
                return Err(std::io::Error::other("injected set_len failure"));
            }
            self.file.set_len(size)
        }

        fn sink_seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.seek_calls += 1;
            if self.fail_seek {
                return Err(std::io::Error::other("injected seek failure"));
            }
            Seek::seek(&mut self.file, pos)
        }
    }

    fn term_record(log_index: u64, term: u64) -> WalRecord {
        WalRecord {
            log_index,
            payload: WalPayload::TermAdvance(LeaderTerm(term)),
        }
    }

    #[test]
    fn wal_always_rolls_back_on_partial_write_and_sync_errors() {
        let tmp = TempDir::new("rvisor-wal-rollback-always");
        let wal_path = tmp.0.join(WAL_FILE_NAME);
        let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

        let mut storage = WalStorage {
            dir: tmp.0.clone(),
            shard_id: 0,
            sync_mode: SyncMode::Always,
            buf_threshold: STACK_FRAME_CAP,
            buf: Vec::new(),
            file: FaultFile::new(file),
            committed_file_len: WAL_HEADER_LEN as u64,
            poisoned: false,
            sync_count: Arc::new(AtomicU64::new(0)),
            diagnostic_sink: None,
            sync_hook: None,
            post_wal_rename_hook: None,
        };

        // Record 1 commits cleanly.
        storage.append(&term_record(1, 2)).unwrap();
        let len_after_1 = storage.committed_file_len;
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);

        // Partial write_all failure on record 2 -> rolls back file length + seek position.
        storage.file.fail_write_after_bytes = Some(11);
        let err = storage.append(&term_record(2, 3)).unwrap_err();
        assert!(matches!(err, LogError::Io(_)));
        assert_eq!(storage.committed_file_len, len_after_1);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);
        assert!(storage.file.set_len_calls >= 1);
        assert!(storage.file.seek_calls >= 1);

        // Full write succeeds, sync_data fails on record 2 -> rolls back again.
        storage.file.fail_write_after_bytes = None;
        storage.file.fail_sync = true;
        let err = storage.append(&term_record(2, 4)).unwrap_err();
        assert!(matches!(err, LogError::Io(_)));
        assert_eq!(storage.committed_file_len, len_after_1);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);

        // Clear fault and append record 2 (term 5) cleanly.
        storage.file.fail_sync = false;
        storage.append(&term_record(2, 5)).unwrap();
        drop(storage);

        let (_, init_term, records, valid_len) =
            load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
        assert_eq!(init_term, LeaderTerm(1));
        assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
        assert_eq!(records, vec![term_record(1, 2), term_record(2, 5)]);
    }

    #[test]
    fn wal_buffered_flushes_before_push_and_never_retains_failed_frame() {
        let tmp = TempDir::new("rvisor-wal-rollback-buffered");
        let wal_path = tmp.0.join(WAL_FILE_NAME);
        let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

        // A TermAdvance frame is 28 bytes (8 prefix + 12 header + 8 payload).
        // Set buf_threshold = 48 so 1 frame fits in buf (28 < 48), and a 2nd frame
        // hits buf.len() + len == 56 >= 48 and MUST flush frame 1 before pushing frame 2.
        let mut storage = WalStorage {
            dir: tmp.0.clone(),
            shard_id: 0,
            sync_mode: SyncMode::Buffered,
            buf_threshold: 48,
            buf: Vec::with_capacity(48),
            file: FaultFile::new(file),
            committed_file_len: WAL_HEADER_LEN as u64,
            poisoned: false,
            sync_count: Arc::new(AtomicU64::new(0)),
            diagnostic_sink: None,
            sync_hook: None,
            post_wal_rename_hook: None,
        };

        // Frame 1 buffers in memory without writing to disk yet.
        storage.append(&term_record(1, 2)).unwrap();
        let buf_len_after_1 = storage.buf.len();
        assert_eq!(buf_len_after_1, 28);
        assert_eq!(storage.committed_file_len, WAL_HEADER_LEN as u64);

        // Frame 2 hits threshold and triggers flush of frame 1 first; inject partial write failure.
        storage.file.fail_write_after_bytes = Some(10);
        let err = storage.append(&term_record(2, 99)).unwrap_err();
        assert!(matches!(err, LogError::Io(_)));
        // File rolled back to WAL header, and `buf` still contains ONLY frame 1 (never frame 2).
        assert_eq!(storage.committed_file_len, WAL_HEADER_LEN as u64);
        assert_eq!(
            fs::metadata(&wal_path).unwrap().len(),
            WAL_HEADER_LEN as u64
        );
        assert_eq!(storage.buf.len(), buf_len_after_1);

        // Clear fault, append frame 2 (term 3): flushes frame 1 cleanly, buffers frame 2 (term 3).
        storage.file.fail_write_after_bytes = None;
        storage.append(&term_record(2, 3)).unwrap();
        assert_eq!(
            storage.committed_file_len,
            (WAL_HEADER_LEN + buf_len_after_1) as u64
        );
        assert_eq!(storage.buf.len(), 28);

        // Inject sync_data failure during sync() -> rolls back frame 2 write, keeps frame 2 in buf.
        storage.file.fail_sync = true;
        let err = storage.sync().unwrap_err();
        assert!(matches!(err, LogError::Io(_)));
        assert_eq!(storage.buf.len(), 28);
        assert_eq!(
            fs::metadata(&wal_path).unwrap().len(),
            (WAL_HEADER_LEN + buf_len_after_1) as u64
        );

        // Retry sync() after fault clears -> commits cleanly with no duplicate records.
        storage.file.fail_sync = false;
        storage.sync().unwrap();
        assert!(storage.buf.is_empty());
        drop(storage);

        let (_, _, records, valid_len) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
        assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
        assert_eq!(records, vec![term_record(1, 2), term_record(2, 3)]);
    }

    #[test]
    fn wal_append_batch_atomic_in_always_mode() {
        let tmp = TempDir::new("rvisor-wal-batch-always");
        let wal_path = tmp.0.join(WAL_FILE_NAME);
        let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

        let mut storage = WalStorage {
            dir: tmp.0.clone(),
            shard_id: 0,
            sync_mode: SyncMode::Always,
            buf_threshold: STACK_FRAME_CAP,
            buf: Vec::new(),
            file: FaultFile::new(file),
            committed_file_len: WAL_HEADER_LEN as u64,
            poisoned: false,
            sync_count: Arc::new(AtomicU64::new(0)),
            diagnostic_sink: None,
            sync_hook: None,
            post_wal_rename_hook: None,
        };

        // Commit record 1 (28 bytes) cleanly.
        storage.append(&term_record(1, 2)).unwrap();
        let len_after_1 = storage.committed_file_len;
        assert_eq!(len_after_1, (WAL_HEADER_LEN + 28) as u64);

        // Inject a failure 36 bytes into the batch write (all 28 bytes of r1 + 8 bytes of r2).
        storage.file.fail_write_after_total_bytes = Some(36);
        let err = storage
            .append_batch(&[term_record(2, 3), term_record(3, 4)])
            .unwrap_err();
        assert!(matches!(err, LogError::Io(_)));
        assert_eq!(storage.committed_file_len, len_after_1);
        assert!(storage.buf.is_empty());
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);
        assert_eq!(storage.file.file.stream_position().unwrap(), len_after_1);

        // Following batch succeeds and reopen replays strictly monotonic committed records.
        storage.file.fail_write_after_total_bytes = None;
        storage
            .append_batch(&[term_record(2, 10), term_record(3, 11)])
            .unwrap();
        drop(storage);

        let (_, _, records, valid_len) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
        assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
        assert_eq!(
            records,
            vec![term_record(1, 2), term_record(2, 10), term_record(3, 11)]
        );
        let reopened = crate::ShardLog::open(&tmp.0, 0, LeaderTerm(1)).unwrap();
        assert_eq!(reopened.log_index(), 3);
        assert_eq!(reopened.leader_term(), LeaderTerm(11));
    }

    #[test]
    fn wal_append_batch_atomic_in_buffered_mode() {
        // Case 1: prior committed record in self.buf (28B), buf_threshold = 48.
        {
            let tmp = TempDir::new("rvisor-wal-batch-buffered-preflush");
            let wal_path = tmp.0.join(WAL_FILE_NAME);
            let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

            let mut storage = WalStorage {
                dir: tmp.0.clone(),
                shard_id: 0,
                sync_mode: SyncMode::Buffered,
                buf_threshold: 48,
                buf: Vec::with_capacity(48),
                file: FaultFile::new(file),
                committed_file_len: WAL_HEADER_LEN as u64,
                poisoned: false,
                sync_count: Arc::new(AtomicU64::new(0)),
                diagnostic_sink: None,
                sync_hook: None,
                post_wal_rename_hook: None,
            };

            // r0 sits buffered (28B).
            storage.append(&term_record(1, 2)).unwrap();
            assert_eq!(storage.buf.len(), 28);
            assert_eq!(storage.committed_file_len, WAL_HEADER_LEN as u64);

            // If flushing prior buf fails, nothing of the new batch is buffered or written.
            storage.file.fail_write_after_total_bytes = Some(10);
            let err = storage
                .append_batch(&[term_record(2, 3), term_record(3, 4)])
                .unwrap_err();
            assert!(matches!(err, LogError::Io(_)));
            assert_eq!(storage.buf.len(), 28);
            assert_eq!(storage.committed_file_len, WAL_HEADER_LEN as u64);
            assert_eq!(
                fs::metadata(&wal_path).unwrap().len(),
                WAL_HEADER_LEN as u64
            );
            assert_eq!(
                storage.file.file.stream_position().unwrap(),
                WAL_HEADER_LEN as u64
            );

            // Let prior buf (28B) flush cleanly, then fail on the write carrying the batch.
            storage.file.fail_write_after_total_bytes = Some(28 + 10);
            let err = storage
                .append_batch(&[term_record(2, 3), term_record(3, 4)])
                .unwrap_err();
            assert!(matches!(err, LogError::Io(_)));
            let len_after_r0 = (WAL_HEADER_LEN + 28) as u64;
            assert!(
                storage.buf.is_empty(),
                "failed batch must not leave a buffered prefix"
            );
            assert_eq!(storage.committed_file_len, len_after_r0);
            assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_r0);
            assert_eq!(storage.file.file.stream_position().unwrap(), len_after_r0);

            // Following batch succeeds and reopen replays strictly monotonic committed records.
            storage.file.fail_write_after_total_bytes = None;
            storage
                .append_batch(&[term_record(2, 10), term_record(3, 11)])
                .unwrap();
            storage.sync().unwrap();
            drop(storage);

            let (_, _, records, valid_len) =
                load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
            assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
            assert_eq!(
                records,
                vec![term_record(1, 2), term_record(2, 10), term_record(3, 11)]
            );
            let reopened = crate::ShardLog::open(&tmp.0, 0, LeaderTerm(1)).unwrap();
            assert_eq!(reopened.log_index(), 3);
            assert_eq!(reopened.leader_term(), LeaderTerm(11));
        }

        // Case 2: direct-write path in Buffered (buf_threshold = 24 < 28B frame),
        // failing 36 bytes into a 56-byte two-record batch (inside the second record).
        {
            let tmp = TempDir::new("rvisor-wal-batch-buffered-direct");
            let wal_path = tmp.0.join(WAL_FILE_NAME);
            let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

            let mut storage = WalStorage {
                dir: tmp.0.clone(),
                shard_id: 0,
                sync_mode: SyncMode::Buffered,
                buf_threshold: 24,
                buf: Vec::with_capacity(24),
                file: FaultFile::new(file),
                committed_file_len: WAL_HEADER_LEN as u64,
                poisoned: false,
                sync_count: Arc::new(AtomicU64::new(0)),
                diagnostic_sink: None,
                sync_hook: None,
                post_wal_rename_hook: None,
            };

            storage.append(&term_record(1, 2)).unwrap();
            let len_after_1 = storage.committed_file_len;
            assert_eq!(len_after_1, (WAL_HEADER_LEN + 28) as u64);
            assert!(storage.buf.is_empty());

            // 36 bytes allows all of r1 (28B) plus 8B of r2 before failing.
            storage.file.fail_write_after_total_bytes = Some(36);
            let err = storage
                .append_batch(&[term_record(2, 3), term_record(3, 4)])
                .unwrap_err();
            assert!(matches!(err, LogError::Io(_)));
            assert!(storage.buf.is_empty());
            assert_eq!(storage.committed_file_len, len_after_1);
            assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);
            assert_eq!(storage.file.file.stream_position().unwrap(), len_after_1);

            storage.file.fail_write_after_total_bytes = None;
            storage
                .append_batch(&[term_record(2, 20), term_record(3, 21)])
                .unwrap();
            storage.sync().unwrap();
            drop(storage);

            let (_, _, records, valid_len) =
                load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
            assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
            assert_eq!(
                records,
                vec![term_record(1, 2), term_record(2, 20), term_record(3, 21)]
            );
            let reopened = crate::ShardLog::open(&tmp.0, 0, LeaderTerm(1)).unwrap();
            assert_eq!(reopened.log_index(), 3);
            assert_eq!(reopened.leader_term(), LeaderTerm(21));
        }
    }

    #[test]
    fn wal_failed_rollback_poisons_storage_until_reopen() {
        let assert_poisoned_io = |res: Result<(), LogError>, label: &str| match res {
            Err(LogError::Io(err)) => {
                assert!(
                    err.to_string().contains("poisoned"),
                    "{label}: expected poisoned Io error, got: {err}"
                );
            }
            other => panic!("{label}: expected poisoned Io error, got: {other:?}"),
        };

        // Sub-case 1: failing truncate after failing sync (complete CRC-valid tail frame remains
        // on disk). Poisoning refuses subsequent writes so later records cannot reuse log_index 2
        // after the un-truncated frame. Existing open-time recovery (`load_existing_wal`) replays
        // any complete CRC-valid tail frame because it cannot distinguish an un-truncated
        // post-write sync failure from a crash after fdatasync.
        {
            let tmp = TempDir::new("rvisor-wal-poison-sync-trunc");
            let wal_path = tmp.0.join(WAL_FILE_NAME);
            let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

            let mut storage = WalStorage {
                dir: tmp.0.clone(),
                shard_id: 0,
                sync_mode: SyncMode::Always,
                buf_threshold: STACK_FRAME_CAP,
                buf: Vec::new(),
                file: FaultFile::new(file),
                committed_file_len: WAL_HEADER_LEN as u64,
                poisoned: false,
                sync_count: Arc::new(AtomicU64::new(0)),
                diagnostic_sink: None,
                sync_hook: None,
                post_wal_rename_hook: None,
            };

            storage.append(&term_record(1, 2)).unwrap();

            storage.file.fail_sync = true;
            storage.file.fail_set_len = true;
            let err = storage.append(&term_record(2, 3)).unwrap_err();
            assert!(matches!(err, LogError::Io(_)));

            // Even after underlying faults clear, every write/flush/sync is refused until reopen.
            storage.file.fail_sync = false;
            storage.file.fail_set_len = false;
            assert_poisoned_io(storage.append(&term_record(2, 4)), "next write 1 (append)");
            assert_poisoned_io(
                storage.append_batch(&[term_record(2, 5), term_record(3, 6)]),
                "next write 2 (append_batch)",
            );
            assert_poisoned_io(storage.flush(), "flush after poison");
            assert_poisoned_io(storage.sync(), "sync after poison");
            drop(storage);

            // Reopen succeeds without corruption; open-time recovery replays the committed prefix
            // plus the complete, CRC-valid un-truncated frame at log_index 2.
            let (_, _, records, valid_len) =
                load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
            assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
            assert_eq!(records, vec![term_record(1, 2), term_record(2, 3)]);
            let reopened = crate::ShardLog::open(&tmp.0, 0, LeaderTerm(1)).unwrap();
            assert_eq!(reopened.log_index(), 2);
            assert_eq!(reopened.leader_term(), LeaderTerm(3));
        }

        // Sub-case 2: failing truncate after partial write (torn tail remains on disk).
        // Open-time recovery detects the torn tail (`frame_end > bytes.len()`), truncates it,
        // and yields strictly the committed prefix.
        {
            let tmp = TempDir::new("rvisor-wal-poison-partial-trunc");
            let wal_path = tmp.0.join(WAL_FILE_NAME);
            let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

            let mut storage = WalStorage {
                dir: tmp.0.clone(),
                shard_id: 0,
                sync_mode: SyncMode::Always,
                buf_threshold: STACK_FRAME_CAP,
                buf: Vec::new(),
                file: FaultFile::new(file),
                committed_file_len: WAL_HEADER_LEN as u64,
                poisoned: false,
                sync_count: Arc::new(AtomicU64::new(0)),
                diagnostic_sink: None,
                sync_hook: None,
                post_wal_rename_hook: None,
            };

            storage.append(&term_record(1, 2)).unwrap();

            storage.file.fail_write_after_bytes = Some(11);
            storage.file.fail_set_len = true;
            let err = storage.append(&term_record(2, 3)).unwrap_err();
            assert!(matches!(err, LogError::Io(_)));

            storage.file.fail_write_after_bytes = None;
            storage.file.fail_set_len = false;
            assert_poisoned_io(storage.append(&term_record(2, 4)), "next write 1");
            assert_poisoned_io(
                storage.append_batch(&[term_record(2, 5), term_record(3, 6)]),
                "next write 2",
            );
            assert_poisoned_io(storage.flush(), "flush");
            assert_poisoned_io(storage.sync(), "sync");
            drop(storage);

            let (_, _, records, valid_len) =
                load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
            assert_eq!(valid_len, (WAL_HEADER_LEN + 28) as u64);
            assert_eq!(fs::metadata(&wal_path).unwrap().len(), valid_len);
            assert_eq!(records, vec![term_record(1, 2)]);
            let reopened = crate::ShardLog::open(&tmp.0, 0, LeaderTerm(1)).unwrap();
            assert_eq!(reopened.log_index(), 1);
            assert_eq!(reopened.leader_term(), LeaderTerm(2));
        }

        // Sub-case 3: failing seek after failing sync (truncate succeeds, seek fails).
        {
            let tmp = TempDir::new("rvisor-wal-poison-sync-seek");
            let wal_path = tmp.0.join(WAL_FILE_NAME);
            let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

            let mut storage = WalStorage {
                dir: tmp.0.clone(),
                shard_id: 0,
                sync_mode: SyncMode::Always,
                buf_threshold: STACK_FRAME_CAP,
                buf: Vec::new(),
                file: FaultFile::new(file),
                committed_file_len: WAL_HEADER_LEN as u64,
                poisoned: false,
                sync_count: Arc::new(AtomicU64::new(0)),
                diagnostic_sink: None,
                sync_hook: None,
                post_wal_rename_hook: None,
            };

            storage.append(&term_record(1, 2)).unwrap();

            storage.file.fail_sync = true;
            storage.file.fail_seek = true;
            let err = storage.append(&term_record(2, 3)).unwrap_err();
            assert!(matches!(err, LogError::Io(_)));

            storage.file.fail_sync = false;
            storage.file.fail_seek = false;
            assert_poisoned_io(storage.append(&term_record(2, 4)), "next write 1");
            assert_poisoned_io(
                storage.append_batch(&[term_record(2, 5), term_record(3, 6)]),
                "next write 2",
            );
            drop(storage);

            let (_, _, records, _) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
            assert_eq!(records, vec![term_record(1, 2)]);
        }
    }

    #[test]
    fn manifest_owner_records_round_trip() {
        let mut frame = [0u8; STACK_FRAME_CAP];
        let with_job = WalRecord {
            log_index: 2,
            payload: WalPayload::ManifestOwner {
                tenant_id: 42,
                manifest: [0xCD; 32],
                job_id: JobId::new(3, 7),
                capture_incarnation: 0x123456789abcdef0,
            },
        };
        let with_job_len = encode_wal_frame(&with_job, &mut frame).unwrap();
        assert_eq!(
            with_job_len,
            WAL_FRAME_PREFIX_LEN + WAL_BODY_HEADER_LEN + 48 + JobId::WIRE_LEN
        );
        let decoded_with_job =
            decode_wal_body(&frame[WAL_FRAME_PREFIX_LEN..with_job_len]).expect("decode with job");
        assert_eq!(decoded_with_job, with_job);
        assert!(matches!(
            decode_wal_body(&frame[WAL_FRAME_PREFIX_LEN..with_job_len - 8]),
            Err(LogError::Corruption(_))
        ));

        let removed = WalRecord {
            log_index: 3,
            payload: WalPayload::RemoveManifestOwner {
                tenant_id: 42,
                manifest: [0xCD; 32],
            },
        };
        let rem_len = encode_wal_frame(&removed, &mut frame).unwrap();
        assert_eq!(rem_len, WAL_FRAME_PREFIX_LEN + WAL_BODY_HEADER_LEN + 40);
        let decoded_rem =
            decode_wal_body(&frame[WAL_FRAME_PREFIX_LEN..rem_len]).expect("decode remove");
        assert_eq!(decoded_rem, removed);
    }

    #[test]
    fn wal_exit_round_trip_and_strict_length_bounds() {
        use rvisor_protocol::{
            Attempt, BlobClass, BlobTag, ExitReason, HashAlgorithm, PlacementEpoch, RECORD_VERSION,
        };

        let record = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: JobId::new(2, 9),
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Exited,
            exited_at_unix_ms: 1_234,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let blob = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0x5A; 32],
        );

        let mut frame = [0u8; STACK_FRAME_CAP];

        let none_rec = WalRecord {
            log_index: 1,
            payload: WalPayload::Exit {
                record,
                result: None,
            },
        };
        let none_len = encode_wal_frame(&none_rec, &mut frame).unwrap();
        assert_eq!(
            none_len,
            WAL_FRAME_PREFIX_LEN + WAL_BODY_HEADER_LEN + ExitRecord::WIRE_LEN + 1
        );
        let none_body = &frame[WAL_FRAME_PREFIX_LEN..none_len];
        assert_eq!(decode_wal_body(none_body).unwrap(), none_rec);

        // Truncated (missing presence byte) and over-long (trailing byte) for None are refused.
        assert!(matches!(
            decode_wal_body(&none_body[..none_body.len() - 1]),
            Err(LogError::Corruption(_))
        ));
        let mut overlong_none = none_body.to_vec();
        overlong_none.push(0);
        assert!(matches!(
            decode_wal_body(&overlong_none),
            Err(LogError::Corruption(_))
        ));

        // Invalid presence discriminant is refused.
        let mut bad_disc = none_body.to_vec();
        *bad_disc.last_mut().unwrap() = 2;
        assert!(matches!(
            decode_wal_body(&bad_disc),
            Err(LogError::Corruption(_))
        ));

        let some_rec = WalRecord {
            log_index: 2,
            payload: WalPayload::Exit {
                record,
                result: Some(blob),
            },
        };
        let some_len = encode_wal_frame(&some_rec, &mut frame).unwrap();
        assert_eq!(
            some_len,
            WAL_FRAME_PREFIX_LEN
                + WAL_BODY_HEADER_LEN
                + ExitRecord::WIRE_LEN
                + 1
                + BlobId::WIRE_LEN
        );
        let some_body = &frame[WAL_FRAME_PREFIX_LEN..some_len];
        assert_eq!(decode_wal_body(some_body).unwrap(), some_rec);

        // Truncated (presence=1 with no blob, or 1 byte short) and over-long are refused.
        assert!(matches!(
            decode_wal_body(&some_body[..WAL_BODY_HEADER_LEN + ExitRecord::WIRE_LEN + 1]),
            Err(LogError::Corruption(_))
        ));
        assert!(matches!(
            decode_wal_body(&some_body[..some_body.len() - 1]),
            Err(LogError::Corruption(_))
        ));
        let mut overlong_some = some_body.to_vec();
        overlong_some.push(0);
        assert!(matches!(
            decode_wal_body(&overlong_some),
            Err(LogError::Corruption(_))
        ));
    }

    #[test]
    fn wal_create_frame_size_boundary_fits_stack_cap_and_round_trips() {
        use rvisor_protocol::{
            AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobKind,
            JobRuntime, JobTier, MESH_ID_BIT, PreemptionOutcome, RECORD_VERSION,
        };

        let request = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 99,
            request_id: [0xAB; 16],
            manifest_digest: [0x11; 32],
            spec_digest: [0x22; 32],
            cpu_millis: 2000,
            memory_mib: 1024,
            deadline_unix_ms: 1_900_000_000_000,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::Spot,
                PreemptionOutcome::Stop,
                false,
            ),
            policy_id: 3,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 77,
            mesh_ids: [
                MESH_ID_BIT | 1,
                MESH_ID_BIT | 2,
                MESH_ID_BIT | 3,
                MESH_ID_BIT | 4,
            ],
            attribution_id: [0xEE; 16],
            origin_request_id: [0; 16],
        };
        let rec = WalRecord {
            log_index: 1,
            payload: WalPayload::Create {
                assigned_job_id: JobId::new(4, 123),
                request,
            },
        };
        let mut frame = [0u8; STACK_FRAME_CAP];
        let frame_len = encode_wal_frame(&rec, &mut frame).unwrap();
        assert_eq!(frame_len, MAX_WAL_CREATE_FRAME_LEN);
        assert_eq!(frame_len, 286);
        assert!(frame_len <= STACK_FRAME_CAP);
        assert_eq!(
            decode_wal_body(&frame[WAL_FRAME_PREFIX_LEN..frame_len]).unwrap(),
            rec
        );

        // Truncation by 1 byte or trailing 1 byte on a create WAL body is refused.
        let body = &frame[WAL_FRAME_PREFIX_LEN..frame_len];
        assert!(matches!(
            decode_wal_body(&body[..body.len() - 1]),
            Err(LogError::Corruption(_))
        ));
        let mut overlong = body.to_vec();
        overlong.push(0);
        assert!(matches!(
            decode_wal_body(&overlong),
            Err(LogError::Corruption(_))
        ));

        // Buffered WalStorage with buf_threshold equal to frame_len writes the 286-byte create
        // frame cleanly without panicking or losing bytes.
        let tmp = TempDir::new("rvisor-wal-create-boundary");
        let wal_path = tmp.0.join(WAL_FILE_NAME);
        let file = create_fresh_wal(&wal_path, 4, LeaderTerm(1)).unwrap();
        let mut storage = WalStorage {
            dir: tmp.0.clone(),
            shard_id: 4,
            sync_mode: SyncMode::Buffered,
            buf_threshold: MAX_WAL_CREATE_FRAME_LEN,
            buf: Vec::new(),
            file,
            committed_file_len: WAL_HEADER_LEN as u64,
            poisoned: false,
            sync_count: Arc::new(AtomicU64::new(0)),
            diagnostic_sink: None,
            sync_hook: None,
            post_wal_rename_hook: None,
        };
        storage.append(&rec).unwrap();
        storage.sync().unwrap();
        drop(storage);

        let (_, _, loaded, _) = load_existing_wal(&wal_path, 4, LeaderTerm(1)).unwrap();
        assert_eq!(loaded, vec![rec]);
    }
}
