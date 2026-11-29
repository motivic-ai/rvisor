#![forbid(unsafe_code)]

//! Restart-surviving atomic worker journal (`--journal-dir`).
//!
//! Persists the highest seen [`LeaderTerm`], active cancellation tombstones,
//! active sandbox metadata (control sockets, exit journal paths, limits), and
//! the undelivered [`ExitRecord`] outbox. Updates are written to a unique
//! temporary file in the same directory, synced, and atomically renamed into
//! place so readers never observe torn state.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    Attempt, ExitRecord, LeaderTerm, PlacementEpoch, RequestId, SandboxId, SandboxLimits, WorkerId,
};

const JOURNAL_MAGIC: [u8; 4] = *b"RVWJ";
const JOURNAL_VERSION: u16 = 1;
const JOURNAL_FILENAME: &str = "worker-journal.bin";

/// Cancellation tombstone persisting across worker restarts until its deadline.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TombstoneRecord {
    pub request_id: RequestId,
    pub attempt: Attempt,
    pub deadline_unix_ms: u64,
}

/// Active sandbox metadata recorded in the worker journal for restart re-attach.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveSandboxRecord {
    pub sandbox_id: SandboxId,
    pub request_id: RequestId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub worker_id: WorkerId,
    pub limits: SandboxLimits,
    pub deadline_unix_ms: u64,
    pub control_socket_path: PathBuf,
    pub exit_journal_path: PathBuf,
}

/// Complete durable worker state snapshot stored in `worker-journal.bin`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct JournalData {
    pub highest_leader_term: LeaderTerm,
    pub tombstones: Vec<TombstoneRecord>,
    pub active_sandboxes: Vec<ActiveSandboxRecord>,
    pub exit_outbox: Vec<ExitRecord>,
}

/// Atomic file store for [`JournalData`] inside `--journal-dir`.
pub struct JournalStore {
    dir: PathBuf,
    file_path: PathBuf,
    tmp_seq: AtomicU64,
}

impl JournalStore {
    /// Open or create the journal directory.
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let file_path = dir.join(JOURNAL_FILENAME);
        Ok(Self {
            dir,
            file_path,
            tmp_seq: AtomicU64::new(0),
        })
    }

    /// Directory path backing this journal store.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Load persisted journal state, returning an empty [`JournalData`] when no
    /// journal file exists yet.
    pub fn load(&self) -> io::Result<JournalData> {
        match fs::read(&self.file_path) {
            Ok(bytes) => decode_journal(&bytes),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(JournalData::default()),
            Err(e) => Err(e),
        }
    }

    /// Atomically persist `data` via temp-file + sync + rename in the journal directory.
    pub fn save(&self, data: &JournalData) -> io::Result<()> {
        let encoded = encode_journal(data)?;
        let seq = self.tmp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self
            .dir
            .join(format!(".worker-journal.tmp.{}.{seq}", std::process::id()));

        let write_result = (|| -> io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(&encoded)?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, &self.file_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        Ok(())
    }
}

/// Return the current wall-clock Unix time in milliseconds (used for tombstone
/// deadlines and synthesized exit timestamps — never for lease durations).
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Read and decode a warden-written atomic exit journal file if present.
pub fn read_exit_journal(path: &Path) -> Option<ExitRecord> {
    let bytes = fs::read(path).ok()?;
    ExitRecord::decode(&bytes).ok()
}

fn encode_journal(data: &JournalData) -> io::Result<Vec<u8>> {
    let mut payload = Vec::with_capacity(256);
    payload.extend_from_slice(&data.highest_leader_term.0.to_le_bytes());

    let tomb_len = u32::try_from(data.tombstones.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "too many tombstones"))?;
    payload.extend_from_slice(&tomb_len.to_le_bytes());
    for t in &data.tombstones {
        payload.extend_from_slice(&t.request_id);
        payload.extend_from_slice(&t.attempt.0.to_le_bytes());
        payload.extend_from_slice(&t.deadline_unix_ms.to_le_bytes());
    }

    let active_len = u32::try_from(data.active_sandboxes.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "too many active sandboxes"))?;
    payload.extend_from_slice(&active_len.to_le_bytes());
    for s in &data.active_sandboxes {
        payload.extend_from_slice(&s.sandbox_id.to_le_bytes());
        payload.extend_from_slice(&s.request_id);
        payload.extend_from_slice(&s.attempt.0.to_le_bytes());
        payload.extend_from_slice(&s.epoch.0.to_le_bytes());
        payload.extend_from_slice(&s.worker_id.to_le_bytes());
        payload.extend_from_slice(&s.limits.cpu_millis.to_le_bytes());
        payload.extend_from_slice(&s.limits.memory_mib.to_le_bytes());
        payload.extend_from_slice(&s.deadline_unix_ms.to_le_bytes());
        put_path(&mut payload, &s.control_socket_path)?;
        put_path(&mut payload, &s.exit_journal_path)?;
    }

    let outbox_len = u32::try_from(data.exit_outbox.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "too many exit outbox entries"))?;
    payload.extend_from_slice(&outbox_len.to_le_bytes());
    for rec in &data.exit_outbox {
        let encoded = rec
            .encode()
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        payload.extend_from_slice(&encoded);
    }

    let checksum = crc32_ieee(&payload);
    let mut out = Vec::with_capacity(12 + payload.len());
    out.extend_from_slice(&JOURNAL_MAGIC);
    out.extend_from_slice(&JOURNAL_VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

fn decode_journal(bytes: &[u8]) -> io::Result<JournalData> {
    if bytes.len() < 12 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "worker journal truncated before header",
        ));
    }
    if bytes[0..4] != JOURNAL_MAGIC {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "worker journal invalid magic",
        ));
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != JOURNAL_VERSION {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unsupported worker journal version {version}"),
        ));
    }
    if bytes[6] != 0 || bytes[7] != 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "worker journal non-zero reserved header bytes",
        ));
    }
    let expected_crc = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let payload = &bytes[12..];
    let actual_crc = crc32_ieee(payload);
    if expected_crc != actual_crc {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "worker journal checksum mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            ),
        ));
    }

    let mut cur = Decoder::new(payload);
    let highest_leader_term = LeaderTerm(cur.get_u64()?);

    let tomb_count = cur.get_u32()? as usize;
    let mut tombstones = Vec::with_capacity(tomb_count.min(4096));
    for _ in 0..tomb_count {
        let request_id = cur.get_array::<16>()?;
        let attempt = Attempt(cur.get_u32()?);
        let deadline_unix_ms = cur.get_u64()?;
        tombstones.push(TombstoneRecord {
            request_id,
            attempt,
            deadline_unix_ms,
        });
    }

    let active_count = cur.get_u32()? as usize;
    let mut active_sandboxes = Vec::with_capacity(active_count.min(1024));
    for _ in 0..active_count {
        let sandbox_id = SandboxId::from_le_bytes(cur.get_array::<10>()?);
        let request_id = cur.get_array::<16>()?;
        let attempt = Attempt(cur.get_u32()?);
        let epoch = PlacementEpoch(cur.get_u64()?);
        let worker_id = cur.get_u64()?;
        let cpu_millis = cur.get_u32()?;
        let memory_mib = cur.get_u32()?;
        let deadline_unix_ms = cur.get_u64()?;
        let control_socket_path = cur.get_path()?;
        let exit_journal_path = cur.get_path()?;
        active_sandboxes.push(ActiveSandboxRecord {
            sandbox_id,
            request_id,
            attempt,
            epoch,
            worker_id,
            limits: SandboxLimits {
                cpu_millis,
                memory_mib,
            },
            deadline_unix_ms,
            control_socket_path,
            exit_journal_path,
        });
    }

    let outbox_count = cur.get_u32()? as usize;
    let mut exit_outbox = Vec::with_capacity(outbox_count.min(4096));
    for _ in 0..outbox_count {
        let raw = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
        let rec = ExitRecord::decode(&raw)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        exit_outbox.push(rec);
    }

    if cur.remaining() != 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("worker journal has {} trailing bytes", cur.remaining()),
        ));
    }

    Ok(JournalData {
        highest_leader_term,
        tombstones,
        active_sandboxes,
        exit_outbox,
    })
}

fn put_path(out: &mut Vec<u8>, path: &Path) -> io::Result<()> {
    let s = path.to_str().ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidInput, "journal path must be valid UTF-8")
    })?;
    let len = u16::try_from(s.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "journal path too long"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn get_slice(&mut self, len: usize) -> io::Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "journal offset overflow"))?;
        if end > self.buf.len() {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "journal truncated",
            ));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn get_array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let s = self.get_slice(N)?;
        Ok(s.try_into().unwrap())
    }

    fn get_u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    fn get_u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.get_array::<4>()?))
    }

    fn get_u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.get_array::<8>()?))
    }

    fn get_path(&mut self) -> io::Result<PathBuf> {
        let len = self.get_u16()? as usize;
        let bytes = self.get_slice(len)?;
        let s = std::str::from_utf8(bytes)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid UTF-8 path in journal"))?;
        Ok(PathBuf::from(s))
    }
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::{ExitReason, RECORD_VERSION};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn journal_roundtrip_and_corruption_detection() {
        let tmp = TempDir::new("rvisor-worker-journal");
        let store = JournalStore::open(tmp.0.clone()).unwrap();
        assert_eq!(store.load().unwrap(), JournalData::default());

        let sample = JournalData {
            highest_leader_term: LeaderTerm(42),
            tombstones: vec![TombstoneRecord {
                request_id: [0xAB; 16],
                attempt: Attempt(2),
                deadline_unix_ms: 9_999_999_999,
            }],
            active_sandboxes: vec![ActiveSandboxRecord {
                sandbox_id: SandboxId::new(3, 100),
                request_id: [0x11; 16],
                attempt: Attempt(1),
                epoch: PlacementEpoch(5),
                worker_id: 9,
                limits: SandboxLimits {
                    cpu_millis: 1000,
                    memory_mib: 256,
                },
                deadline_unix_ms: 8_888_888_888,
                control_socket_path: tmp.0.join("s-3-64.sock"),
                exit_journal_path: tmp.0.join("e-3-64.bin"),
            }],
            exit_outbox: vec![ExitRecord {
                record_version: RECORD_VERSION,
                sandbox_id: SandboxId::new(1, 7),
                reason: ExitReason::Exited,
                worker_id: 9,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_000_000,
            }],
        };

        store.save(&sample).unwrap();
        assert_eq!(store.load().unwrap(), sample);

        // Corrupt a payload byte and confirm CRC detection rejects it.
        let mut raw = fs::read(tmp.0.join(JOURNAL_FILENAME)).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        fs::write(tmp.0.join(JOURNAL_FILENAME), &raw).unwrap();
        assert!(store.load().is_err());
    }
}
