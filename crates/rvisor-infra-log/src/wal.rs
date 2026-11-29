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

use rvisor_protocol::{
    ExitRecord, LeaderTerm, PlacementRecord, SandboxCreateRequest, SandboxId, ShardId,
};

use crate::error::LogError;
use crate::util::crc32;

pub(crate) const WAL_FILE_NAME: &str = "wal.log";
pub(crate) const WAL_TMP_NAME: &str = "wal.log.tmp";
pub(crate) const SNAPSHOT_FILE_NAME: &str = "snapshot.bin";
pub(crate) const SNAPSHOT_TMP_NAME: &str = "snapshot.bin.tmp";

pub(crate) const WAL_MAGIC: [u8; 4] = *b"RVWL";
pub(crate) const WAL_FORMAT_VERSION: u16 = 1;
pub(crate) const WAL_HEADER_LEN: usize = 16; // magic[4] + version[2] + shard_id[2] + initial_leader_term[8]

pub(crate) const SNAPSHOT_MAGIC: [u8; 4] = *b"RVSS";
pub(crate) const SNAPSHOT_FORMAT_VERSION: u16 = 1;

const WAL_KIND_CREATE: u8 = 1;
const WAL_KIND_PLACEMENT: u8 = 2;
const WAL_KIND_EXIT: u8 = 3;
const WAL_KIND_TERM_ADVANCE: u8 = 4;

const WAL_FRAME_PREFIX_LEN: usize = 8; // body_len (u32) + crc32 (u32)
const WAL_BODY_HEADER_LEN: usize = 12; // log_index (u64) + kind (u8) + reserved ([u8; 3])
const MAX_WAL_BODY_LEN: usize = 4096;
const STACK_FRAME_CAP: usize = 256;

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
        assigned_sandbox_id: SandboxId,
        request: SandboxCreateRequest,
    },
    Placement(PlacementRecord),
    Exit(ExitRecord),
    TermAdvance(LeaderTerm),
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

pub(crate) struct WalStorage {
    dir: PathBuf,
    shard_id: ShardId,
    sync_mode: SyncMode,
    buf_threshold: usize,
    buf: Vec<u8>,
    file: File,
}

impl WalStorage {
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
        let (file, wal_initial_term, wal_records) = if wal_path.is_file() {
            load_existing_wal(&wal_path, shard_id, initial_leader_term)?
        } else {
            let f = create_fresh_wal(&wal_path, shard_id, initial_leader_term)?;
            sync_dir(&dir)?;
            (f, initial_leader_term, Vec::new())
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
            },
        })
    }

    pub(crate) fn append(&mut self, record: &WalRecord) -> Result<(), LogError> {
        let mut frame = [0u8; STACK_FRAME_CAP];
        let len = encode_wal_frame(record, &mut frame)?;
        match self.sync_mode {
            SyncMode::Always => {
                if !self.buf.is_empty() {
                    self.file.write_all(&self.buf)?;
                    self.buf.clear();
                }
                self.file.write_all(&frame[..len])?;
                self.file.sync_data()?;
            }
            SyncMode::Buffered => {
                if self.buf.len() + len > self.buf_threshold && !self.buf.is_empty() {
                    self.file.write_all(&self.buf)?;
                    self.buf.clear();
                }
                self.buf.extend_from_slice(&frame[..len]);
                if self.buf.len() >= self.buf_threshold {
                    self.file.write_all(&self.buf)?;
                    self.buf.clear();
                }
            }
        }
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> Result<(), LogError> {
        if !self.buf.is_empty() {
            self.file.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    pub(crate) fn sync(&mut self) -> Result<(), LogError> {
        self.flush()?;
        self.file.sync_data()?;
        Ok(())
    }

    /// Atomically replace `snapshot.bin` and rotate `wal.log` to a fresh empty WAL.
    pub(crate) fn write_snapshot_and_rotate(
        &mut self,
        snapshot_bytes: &[u8],
        leader_term: LeaderTerm,
    ) -> Result<(), LogError> {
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
        sync_dir(&self.dir)?;

        let mut new_file = OpenOptions::new().read(true).write(true).open(&wal_path)?;
        new_file.seek(SeekFrom::End(0))?;
        self.file = new_file;
        self.buf.clear();
        Ok(())
    }
}

impl Drop for WalStorage {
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
) -> Result<(File, LeaderTerm, Vec<WalRecord>), LogError> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;

    if bytes.is_empty() {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&wal_header_bytes(expected_shard, fallback_term))?;
        file.sync_all()?;
        return Ok((file, fallback_term, Vec::new()));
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

        let frame_end = offset + WAL_FRAME_PREFIX_LEN + body_len;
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

    if truncated_tail {
        file.set_len(offset as u64)?;
        file.sync_all()?;
    }
    file.seek(SeekFrom::Start(offset as u64))?;
    Ok((file, initial_term, records))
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
            assigned_sandbox_id,
            request,
        } => {
            out[body_start + 8] = WAL_KIND_CREATE;
            let req_bytes = request.encode()?;
            out[payload_start..payload_start + SandboxId::WIRE_LEN]
                .copy_from_slice(&assigned_sandbox_id.to_le_bytes());
            out[payload_start + SandboxId::WIRE_LEN
                ..payload_start + SandboxId::WIRE_LEN + SandboxCreateRequest::WIRE_LEN]
                .copy_from_slice(&req_bytes);
            SandboxId::WIRE_LEN + SandboxCreateRequest::WIRE_LEN
        }
        WalPayload::Placement(p) => {
            out[body_start + 8] = WAL_KIND_PLACEMENT;
            let p_bytes = p.encode()?;
            out[payload_start..payload_start + PlacementRecord::WIRE_LEN].copy_from_slice(&p_bytes);
            PlacementRecord::WIRE_LEN
        }
        WalPayload::Exit(e) => {
            out[body_start + 8] = WAL_KIND_EXIT;
            let e_bytes = e.encode()?;
            out[payload_start..payload_start + ExitRecord::WIRE_LEN].copy_from_slice(&e_bytes);
            ExitRecord::WIRE_LEN
        }
        WalPayload::TermAdvance(term) => {
            out[body_start + 8] = WAL_KIND_TERM_ADVANCE;
            out[payload_start..payload_start + 8].copy_from_slice(&term.0.to_le_bytes());
            8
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
    let kind = body[8];
    if body[9..12] != [0, 0, 0] {
        return Err(LogError::Corruption(
            "non-zero reserved bytes in WAL body header".into(),
        ));
    }
    let payload_bytes = &body[WAL_BODY_HEADER_LEN..];
    let payload = match kind {
        WAL_KIND_CREATE => {
            let expected = SandboxId::WIRE_LEN + SandboxCreateRequest::WIRE_LEN;
            if payload_bytes.len() != expected {
                return Err(LogError::Corruption(format!(
                    "WAL create payload length mismatch: expected {expected}, got {}",
                    payload_bytes.len()
                )));
            }
            let assigned_sandbox_id =
                SandboxId::from_le_bytes(payload_bytes[0..SandboxId::WIRE_LEN].try_into().unwrap());
            let request = SandboxCreateRequest::decode(&payload_bytes[SandboxId::WIRE_LEN..])?;
            WalPayload::Create {
                assigned_sandbox_id,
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
            if payload_bytes.len() != ExitRecord::WIRE_LEN {
                return Err(LogError::Corruption(format!(
                    "WAL exit payload length mismatch: got {}",
                    payload_bytes.len()
                )));
            }
            WalPayload::Exit(ExitRecord::decode(payload_bytes)?)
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
