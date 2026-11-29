#![forbid(unsafe_code)]

//! Append-only framed write-ahead log with slice-by-8 IEEE CRC32 checksums.
//!
//! Shared identically across all benchmark arms so WAL encoding, syscalls,
//! checksum cost, and `fdatasync` behaviour are apples-to-apples.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const WAL_MAGIC: [u8; 4] = *b"RMWL";
const FRAME_KIND_ENTRY: u8 = 1;
const FRAME_KIND_HARD_STATE: u8 = 2;
const HEADER_LEN: usize = 32;

/// Durability level enforced on every quorum log write.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum DurabilityMode {
    /// Replicated in memory across quorum; no disk I/O.
    Mem,
    /// Written to OS page cache via `write_all` on quorum; no `fdatasync`.
    WalWrite,
    /// Written to WAL and flushed via `File::sync_data()` (`fdatasync`) on quorum.
    WalFdatasync,
}

impl DurabilityMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mem => "mem",
            Self::WalWrite => "wal-write",
            Self::WalFdatasync => "wal-fdatasync",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "mem" => Ok(Self::Mem),
            "wal-write" => Ok(Self::WalWrite),
            "wal-fdatasync" => Ok(Self::WalFdatasync),
            other => Err(format!(
                "unknown durability mode `{other}` (expected mem, wal-write, or wal-fdatasync)"
            )),
        }
    }
}

/// Recovered log entry frame from a WAL file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalEntryRecord {
    pub term: u64,
    pub index: u64,
    pub payload: Vec<u8>,
}

/// Recovered Raft hard-state frame from a WAL file.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HardStateRecord {
    pub term: u64,
    pub voted_for: u64,
    pub commit: u64,
}

/// Append-only WAL backed by a single file with a reusable staging buffer so
/// group-committed batches coalesce into a single `write_all` + optional `sync_data`.
pub struct WalFile {
    mode: DurabilityMode,
    path: Option<PathBuf>,
    file: Option<File>,
    stage: Vec<u8>,
    bytes_written: u64,
    sync_count: u64,
}

impl WalFile {
    /// Open or create a WAL file at `path` (or a no-op handle for `DurabilityMode::Mem`).
    pub fn open(mode: DurabilityMode, path: Option<&Path>) -> io::Result<Self> {
        if mode == DurabilityMode::Mem {
            return Ok(Self {
                mode,
                path: None,
                file: None,
                stage: Vec::new(),
                bytes_written: 0,
                sync_count: 0,
            });
        }
        let path = path
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "WAL path required"))?
            .to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        Ok(Self {
            mode,
            path: Some(path),
            file: Some(file),
            stage: Vec::with_capacity(1024 * 1024),
            bytes_written: 0,
            sync_count: 0,
        })
    }

    pub fn mode(&self) -> DurabilityMode {
        self.mode
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn sync_count(&self) -> u64 {
        self.sync_count
    }

    /// Persist a Raft hard-state update (term, voted_for, commit).
    pub fn write_hard_state(&mut self, hs: HardStateRecord) -> io::Result<()> {
        if self.mode == DurabilityMode::Mem {
            return Ok(());
        }
        self.stage.clear();
        let mut payload = [0u8; 24];
        payload[0..8].copy_from_slice(&hs.term.to_le_bytes());
        payload[8..16].copy_from_slice(&hs.voted_for.to_le_bytes());
        payload[16..24].copy_from_slice(&hs.commit.to_le_bytes());
        encode_frame(
            &mut self.stage,
            FRAME_KIND_HARD_STATE,
            hs.term,
            hs.commit,
            &payload,
        );
        self.flush_stage()
    }

    /// Persist a batch of log entries in a single `write_all` + optional `sync_data` (group commit).
    pub fn append_batch<'a, I>(&mut self, entries: I) -> io::Result<()>
    where
        I: IntoIterator<Item = (u64, u64, &'a [u8])>,
    {
        if self.mode == DurabilityMode::Mem {
            return Ok(());
        }
        self.stage.clear();
        for (term, index, payload) in entries {
            encode_frame(&mut self.stage, FRAME_KIND_ENTRY, term, index, payload);
        }
        if self.stage.is_empty() {
            return Ok(());
        }
        self.flush_stage()
    }

    /// Persist hard-state and a batch of entries together in ONE `write_all` + optional `sync_data`.
    pub fn append_batch_with_hard_state<'a, I>(
        &mut self,
        hs: Option<HardStateRecord>,
        entries: I,
    ) -> io::Result<()>
    where
        I: IntoIterator<Item = (u64, u64, &'a [u8])>,
    {
        if self.mode == DurabilityMode::Mem {
            return Ok(());
        }
        self.stage.clear();
        if let Some(hs) = hs {
            let mut payload = [0u8; 24];
            payload[0..8].copy_from_slice(&hs.term.to_le_bytes());
            payload[8..16].copy_from_slice(&hs.voted_for.to_le_bytes());
            payload[16..24].copy_from_slice(&hs.commit.to_le_bytes());
            encode_frame(
                &mut self.stage,
                FRAME_KIND_HARD_STATE,
                hs.term,
                hs.commit,
                &payload,
            );
        }
        for (term, index, payload) in entries {
            encode_frame(&mut self.stage, FRAME_KIND_ENTRY, term, index, payload);
        }
        if self.stage.is_empty() {
            return Ok(());
        }
        self.flush_stage()
    }

    fn flush_stage(&mut self) -> io::Result<()> {
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        file.write_all(&self.stage)?;
        self.bytes_written += self.stage.len() as u64;
        if self.mode == DurabilityMode::WalFdatasync {
            file.sync_data()?;
            self.sync_count += 1;
        }
        Ok(())
    }

    /// Replay all valid framed records from the beginning of the WAL file.
    pub fn replay(&mut self) -> io::Result<(Option<HardStateRecord>, Vec<WalEntryRecord>)> {
        let Some(file) = self.file.as_mut() else {
            return Ok((None, Vec::new()));
        };
        file.seek(SeekFrom::Start(0))?;
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;

        let mut pos = 0usize;
        let mut last_hs = None;
        let mut entries = Vec::new();
        while pos + HEADER_LEN <= raw.len() {
            if raw[pos..pos + 4] != WAL_MAGIC {
                break;
            }
            let kind = raw[pos + 4];
            let term = u64::from_le_bytes(raw[pos + 8..pos + 16].try_into().unwrap());
            let index = u64::from_le_bytes(raw[pos + 16..pos + 24].try_into().unwrap());
            let payload_len =
                u32::from_le_bytes(raw[pos + 24..pos + 28].try_into().unwrap()) as usize;
            let expected_crc = u32::from_le_bytes(raw[pos + 28..pos + 32].try_into().unwrap());
            let end = pos + HEADER_LEN + payload_len;
            if end > raw.len() {
                break;
            }
            let payload = &raw[pos + HEADER_LEN..end];
            let mut crc_hdr = [0u8; 20];
            crc_hdr[0] = kind;
            crc_hdr[4..12].copy_from_slice(&term.to_le_bytes());
            crc_hdr[12..20].copy_from_slice(&index.to_le_bytes());
            let actual_crc = crc32_update(crc32_ieee(&crc_hdr), payload);
            if actual_crc != expected_crc {
                break;
            }
            match kind {
                FRAME_KIND_HARD_STATE if payload.len() == 24 => {
                    last_hs = Some(HardStateRecord {
                        term: u64::from_le_bytes(payload[0..8].try_into().unwrap()),
                        voted_for: u64::from_le_bytes(payload[8..16].try_into().unwrap()),
                        commit: u64::from_le_bytes(payload[16..24].try_into().unwrap()),
                    });
                }
                FRAME_KIND_ENTRY => {
                    entries.push(WalEntryRecord {
                        term,
                        index,
                        payload: payload.to_vec(),
                    });
                }
                _ => break,
            }
            pos = end;
        }
        file.seek(SeekFrom::End(0))?;
        Ok((last_hs, entries))
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

fn encode_frame(buf: &mut Vec<u8>, kind: u8, term: u64, index: u64, payload: &[u8]) {
    let mut crc_hdr = [0u8; 20];
    crc_hdr[0] = kind;
    crc_hdr[4..12].copy_from_slice(&term.to_le_bytes());
    crc_hdr[12..20].copy_from_slice(&index.to_le_bytes());
    let crc = crc32_update(crc32_ieee(&crc_hdr), payload);

    buf.extend_from_slice(&WAL_MAGIC);
    buf.push(kind);
    buf.extend_from_slice(&[0u8; 3]);
    buf.extend_from_slice(&term.to_le_bytes());
    buf.extend_from_slice(&index.to_le_bytes());
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(&crc.to_le_bytes());
    buf.extend_from_slice(payload);
}

// Slice-by-8 IEEE 802.3 CRC32 (pure safe Rust, ~3-5 GB/s on modern x86-64).
const fn make_crc32_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            if c & 1 != 0 {
                c = 0xEDB8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            k += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut t = 1usize;
    while t < 8 {
        let mut j = 0usize;
        while j < 256 {
            let prev = tables[t - 1][j];
            tables[t][j] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            j += 1;
        }
        t += 1;
    }
    tables
}

static CRC32_TABLES: [[u32; 256]; 8] = make_crc32_tables();

/// Compute IEEE CRC32 over `data`.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// Incrementally update an IEEE CRC32 checksum.
pub fn crc32_update(initial: u32, data: &[u8]) -> u32 {
    let mut crc = !initial;
    let (chunks, remainder) = data.as_chunks::<8>();
    for chunk in chunks {
        let lo = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ crc;
        let hi = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        crc = CRC32_TABLES[7][(lo & 0xFF) as usize]
            ^ CRC32_TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[4][((lo >> 24) & 0xFF) as usize]
            ^ CRC32_TABLES[3][(hi & 0xFF) as usize]
            ^ CRC32_TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[0][((hi >> 24) & 0xFF) as usize];
    }
    for &b in remainder {
        crc = (crc >> 8) ^ CRC32_TABLES[0][((crc ^ (b as u32)) & 0xFF) as usize];
    }
    !crc
}
