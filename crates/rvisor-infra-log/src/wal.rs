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
    BlobId, Digest, ExitRecord, JobCreateRequest, JobGroupSpec, JobId, LeaderTerm, PlacementRecord,
    ProjectId, ShardId,
};

use crate::error::LogError;
use crate::util::crc32;

pub(crate) const WAL_FILE_NAME: &str = "wal.log";
pub(crate) const WAL_TMP_NAME: &str = "wal.log.tmp";
pub(crate) const SNAPSHOT_FILE_NAME: &str = "snapshot.bin";
pub(crate) const SNAPSHOT_TMP_NAME: &str = "snapshot.bin.tmp";

pub(crate) const WAL_MAGIC: [u8; 4] = rvisor_protocol::magic::LOG_WAL_MAGIC;
/// Version 2 carries v2 fixed-layout log records (256-byte `JobCreateRequest`); version 1 is refused.
pub(crate) const WAL_FORMAT_VERSION: u16 = 2;
pub(crate) const WAL_HEADER_LEN: usize = 16; // magic[4] + version[2] + shard_id[2] + initial_leader_term[8]

pub(crate) const SNAPSHOT_MAGIC: [u8; 4] = rvisor_protocol::magic::LOG_SNAPSHOT_MAGIC;
/// Version 3 carries v2 fixed-layout log records (256-byte `JobCreateRequest`); versions 1 and 2 are refused.
pub(crate) const SNAPSHOT_FORMAT_VERSION: u16 = 3;

const WAL_KIND_CREATE: u8 = 1;
const WAL_KIND_PLACEMENT: u8 = 2;
const WAL_KIND_EXIT: u8 = 3;
const WAL_KIND_TERM_ADVANCE: u8 = 4;
const WAL_KIND_MANIFEST_OWNER: u8 = 5;
const WAL_KIND_REMOVE_MANIFEST_OWNER: u8 = 6;
const WAL_KIND_REGISTER_GROUP: u8 = 7;
const WAL_KIND_REMOVE_GROUP: u8 = 8;
const WAL_KIND_RECORD_SNAPSHOT_VIVID_VIEW: u8 = 9;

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
        tenant_id: ProjectId,
        manifest: Digest,
        job_id: JobId,
        capture_incarnation: u64,
    },
    /// Kind 6. Removes `(tenant_id, manifest)` from `manifest_owners` and clears `last_snapshot`
    /// on any job of `tenant_id` pointing at `manifest`.
    RemoveManifestOwner {
        tenant_id: ProjectId,
        manifest: Digest,
    },
    /// Kind 7. Durably registers a `JobGroup` and its ordered member `JobId`s (`#2901`).
    RegisterGroup {
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
        created_unix_ms: u64,
    },
    /// Kind 8. Durably removes a registered `JobGroup` (`#2901`).
    RemoveGroup {
        group_id: u64,
    },
    /// Kind 9. Durably records a Vivid snapshot's `cpu_tag` and `machine_view_digest` (`#2156`).
    RecordSnapshotVividView {
        manifest: Digest,
        cpu_tag: Option<String>,
        machine_view_digest: Digest,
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
        if matches!(record.payload, WalPayload::RegisterGroup { .. }) {
            let encoded = encode_wal_frame_vec(record)?;
            return self.append_encoded(&encoded);
        }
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
            if matches!(record.payload, WalPayload::RegisterGroup { .. }) {
                let vec_frame = encode_wal_frame_vec(record)?;
                encoded.extend_from_slice(&vec_frame);
            } else {
                let len = encode_wal_frame(record, &mut frame)?;
                encoded.extend_from_slice(&frame[..len]);
            }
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
        WalPayload::RemoveGroup { group_id } => {
            out[body_start + 8] = WAL_KIND_REMOVE_GROUP;
            out[payload_start..payload_start + 8].copy_from_slice(&group_id.to_le_bytes());
            8
        }
        WalPayload::RecordSnapshotVividView {
            manifest,
            cpu_tag,
            machine_view_digest,
        } => {
            let tag_bytes: &[u8] = match cpu_tag {
                Some(tag) => {
                    rvisor_protocol::validate_vivid_cpu_tag(tag)?;
                    tag.as_bytes()
                }
                None => &[],
            };
            let tag_len = u8::try_from(tag_bytes.len())
                .map_err(|_| LogError::Corruption("WAL vivid cpu_tag length exceeds u8".into()))?;
            out[body_start + 8] = WAL_KIND_RECORD_SNAPSHOT_VIVID_VIEW;
            out[payload_start..payload_start + 32].copy_from_slice(manifest);
            out[payload_start + 32..payload_start + 64].copy_from_slice(machine_view_digest);
            out[payload_start + 64] = tag_len;
            out[payload_start + 65..payload_start + 65 + tag_bytes.len()]
                .copy_from_slice(tag_bytes);
            65 + tag_bytes.len()
        }
        WalPayload::RegisterGroup { .. } => {
            return Err(LogError::Corruption(
                "RegisterGroup must use variable-length WAL encoder".into(),
            ));
        }
    };

    let body_len = WAL_BODY_HEADER_LEN + payload_len;
    let crc = crc32(&out[body_start..body_start + body_len]);
    out[0..4].copy_from_slice(&(body_len as u32).to_le_bytes());
    out[4..8].copy_from_slice(&crc.to_le_bytes());
    Ok(WAL_FRAME_PREFIX_LEN + body_len)
}

fn encode_wal_frame_vec(record: &WalRecord) -> Result<Vec<u8>, LogError> {
    let WalPayload::RegisterGroup {
        spec,
        member_job_ids,
        created_unix_ms,
    } = &record.payload
    else {
        let mut stack = [0u8; STACK_FRAME_CAP];
        let len = encode_wal_frame(record, &mut stack)?;
        return Ok(stack[..len].to_vec());
    };
    let spec_bytes = spec.encode()?;
    let spec_len = u16::try_from(spec_bytes.len())
        .map_err(|_| LogError::Corruption("WAL register group spec exceeds u16 length".into()))?;
    let member_count = u16::try_from(member_job_ids.len())
        .map_err(|_| LogError::Corruption("WAL register group member count exceeds u16".into()))?;
    let payload_len = 8 + 2 + spec_bytes.len() + 2 + member_job_ids.len() * JobId::WIRE_LEN;
    let body_len = WAL_BODY_HEADER_LEN + payload_len;
    if body_len > MAX_WAL_BODY_LEN {
        return Err(LogError::Corruption(format!(
            "WAL register group body length {body_len} exceeds max {MAX_WAL_BODY_LEN}"
        )));
    }
    let mut out = Vec::with_capacity(WAL_FRAME_PREFIX_LEN + body_len);
    out.resize(WAL_FRAME_PREFIX_LEN, 0);
    out.extend_from_slice(&record.log_index.to_le_bytes());
    out.push(WAL_KIND_REGISTER_GROUP);
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&created_unix_ms.to_le_bytes());
    out.extend_from_slice(&spec_len.to_le_bytes());
    out.extend_from_slice(&spec_bytes);
    out.extend_from_slice(&member_count.to_le_bytes());
    for job_id in member_job_ids {
        out.extend_from_slice(&job_id.to_le_bytes());
    }
    let crc = crc32(&out[WAL_FRAME_PREFIX_LEN..]);
    out[0..4].copy_from_slice(&(body_len as u32).to_le_bytes());
    out[4..8].copy_from_slice(&crc.to_le_bytes());
    Ok(out)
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
        WAL_KIND_REGISTER_GROUP => {
            if payload_bytes.len() < 12 {
                return Err(LogError::Corruption(format!(
                    "WAL register group payload too short: got {}",
                    payload_bytes.len()
                )));
            }
            let created_unix_ms = u64::from_le_bytes(payload_bytes[0..8].try_into().unwrap());
            let spec_len = usize::from(u16::from_le_bytes([payload_bytes[8], payload_bytes[9]]));
            let spec_end = 10 + spec_len;
            if payload_bytes.len() < spec_end + 2 {
                return Err(LogError::Corruption(
                    "WAL register group truncated before member count".into(),
                ));
            }
            let spec = JobGroupSpec::decode(&payload_bytes[10..spec_end])?;
            let member_count = usize::from(u16::from_le_bytes([
                payload_bytes[spec_end],
                payload_bytes[spec_end + 1],
            ]));
            let expected_len = spec_end + 2 + member_count * JobId::WIRE_LEN;
            if payload_bytes.len() != expected_len {
                return Err(LogError::Corruption(format!(
                    "WAL register group payload length mismatch: expected {expected_len}, got {}",
                    payload_bytes.len()
                )));
            }
            let mut member_job_ids = Vec::with_capacity(member_count);
            let mut pos = spec_end + 2;
            for _ in 0..member_count {
                member_job_ids.push(JobId::from_le_bytes(
                    payload_bytes[pos..pos + JobId::WIRE_LEN]
                        .try_into()
                        .unwrap(),
                ));
                pos += JobId::WIRE_LEN;
            }
            WalPayload::RegisterGroup {
                spec,
                member_job_ids,
                created_unix_ms,
            }
        }
        WAL_KIND_REMOVE_GROUP => {
            if payload_bytes.len() != 8 {
                return Err(LogError::Corruption(format!(
                    "WAL remove group payload length mismatch: got {}",
                    payload_bytes.len()
                )));
            }
            WalPayload::RemoveGroup {
                group_id: u64::from_le_bytes(payload_bytes[0..8].try_into().unwrap()),
            }
        }
        WAL_KIND_RECORD_SNAPSHOT_VIVID_VIEW => {
            if payload_bytes.len() < 65 {
                return Err(LogError::Corruption(format!(
                    "WAL record snapshot vivid view payload too short: got {}",
                    payload_bytes.len()
                )));
            }
            let manifest: Digest = payload_bytes[0..32].try_into().unwrap();
            let machine_view_digest: Digest = payload_bytes[32..64].try_into().unwrap();
            let tag_len = usize::from(payload_bytes[64]);
            if payload_bytes.len() != 65 + tag_len {
                return Err(LogError::Corruption(format!(
                    "WAL record snapshot vivid view length mismatch: expected {}, got {}",
                    65 + tag_len,
                    payload_bytes.len()
                )));
            }
            let cpu_tag = if tag_len == 0 {
                None
            } else {
                let s = std::str::from_utf8(&payload_bytes[65..65 + tag_len]).map_err(|err| {
                    LogError::Corruption(format!("WAL vivid cpu_tag invalid UTF-8: {err}"))
                })?;
                rvisor_protocol::validate_vivid_cpu_tag(s)?;
                Some(s.to_owned())
            };
            WalPayload::RecordSnapshotVividView {
                manifest,
                cpu_tag,
                machine_view_digest,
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
#[path = "wal_test.rs"]
mod tests;
