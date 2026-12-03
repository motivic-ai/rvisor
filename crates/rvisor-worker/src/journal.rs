#![forbid(unsafe_code)]

//! Restart-surviving atomic worker journal (`--journal-dir`).
//!
//! Persists the highest seen [`LeaderTerm`], active cancellation tombstones,
//! active sandbox metadata (control sockets, exit journal paths, limits), and
//! the undelivered [`ExitRecord`] outbox. Updates are written to a unique
//! temporary file in the same directory, synced, and atomically renamed into
//! place so readers never observe torn state.

use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    Attempt, BlobId, ExitRecord, JobId, JobLimits, JobRuntime, LeaderTerm, PlacementEpoch,
    RequestId, WorkerId,
};

const JOURNAL_MAGIC: [u8; 4] = *b"RVWJ";
const JOURNAL_VERSION: u16 = 5;
const JOURNAL_FILENAME: &str = "worker-journal.bin";
const LOCK_FILENAME: &str = "worker.lock";
/// How long [`JournalStore::open`] keeps trying a held lock, and its sleep between tries. A
/// child forked while the lock's descriptor is open holds a copy of it until its `exec`.
const LOCK_WAIT: Duration = Duration::from_secs(1);
const LOCK_PAUSE: Duration = Duration::from_millis(1);

/// Terminal outcome of a completed spawn request persisted until its request
/// deadline so retries after worker restarts stay idempotent.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum CompletedOutcome {
    Exited = 1,
    Failed = 2,
}

/// Completed (exited or startup-failed) `(request_id, attempt)` record
/// persisted in the worker journal until `deadline_unix_ms`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletedRequestRecord {
    pub request_id: RequestId,
    pub attempt: Attempt,
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    pub deadline_unix_ms: u64,
    pub outcome: CompletedOutcome,
    pub code: i32,
    pub message: String,
}

/// Cancellation tombstone persisting across worker restarts until its deadline.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TombstoneRecord {
    pub request_id: RequestId,
    pub attempt: Attempt,
    pub deadline_unix_ms: u64,
}

/// Active job metadata recorded in the worker journal for restart re-attach.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveSandboxRecord {
    pub job_id: JobId,
    pub request_id: RequestId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub worker_id: WorkerId,
    pub limits: JobLimits,
    pub deadline_unix_ms: u64,
    pub control_socket_path: PathBuf,
    pub exit_journal_path: PathBuf,
    pub runtime: JobRuntime,
    pub is_image_build: bool,
}

/// Undelivered exit outbox entry pairing an [`ExitRecord`] with its job result
/// [`BlobId`] (`BlobId::ZERO` when the job carries no result).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExitOutboxRecord {
    pub record: ExitRecord,
    pub result: BlobId,
}

/// Complete durable worker state snapshot stored in `worker-journal.bin`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct JournalData {
    pub highest_leader_term: LeaderTerm,
    pub tombstones: Vec<TombstoneRecord>,
    pub active_jobs: Vec<ActiveSandboxRecord>,
    pub completed_requests: Vec<CompletedRequestRecord>,
    pub exit_outbox: Vec<ExitOutboxRecord>,
}

/// Atomic file store for [`JournalData`] inside `--journal-dir`.
///
/// Holds an exclusive advisory lock on `worker.lock` in the directory for as long as it
/// lives, so one directory has one worker.
pub struct JournalStore {
    dir: PathBuf,
    file_path: PathBuf,
    tmp_seq: AtomicU64,
    lock: File,
}

impl Drop for JournalStore {
    /// Unlocks, where closing alone would leave the lock with a copy of the descriptor.
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

impl JournalStore {
    /// Open or create the journal directory and take its lock, failing when a try at or
    /// after [`LOCK_WAIT`] still finds it held.
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        let start = Instant::now();
        Self::open_with(dir, || start.elapsed(), || thread::sleep(LOCK_PAUSE))
    }

    fn open_with(
        dir: PathBuf,
        mut waited: impl FnMut() -> Duration,
        mut pause: impl FnMut(),
    ) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK_FILENAME))?;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if waited() < LOCK_WAIT => pause(),
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        ErrorKind::ResourceBusy,
                        format!(
                            "journal directory `{}` is held by another worker",
                            dir.display()
                        ),
                    ));
                }
                Err(TryLockError::Error(err)) => return Err(err),
            }
        }
        let file_path = dir.join(JOURNAL_FILENAME);
        Ok(Self {
            dir,
            file_path,
            tmp_seq: AtomicU64::new(0),
            lock,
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

        // Best-effort parent directory sync so the atomic rename is durable
        // (may be unsupported on some virtual filesystems).
        if let Ok(dir) = File::open(&self.dir) {
            let _ = dir.sync_all();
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

/// Read and decode a warden-written atomic exit journal file if present and valid.
///
/// Uses [`rvisor_warden_control::ExitJournal::try_read_file`] so truncated or
/// trailing-garbage files are rejected cleanly.
pub fn read_exit_journal(path: &Path) -> Option<ExitRecord> {
    match rvisor_warden_control::ExitJournal::try_read_file(path) {
        Ok(rec) => rec,
        Err(err) => {
            eprintln!(
                "rvisor-worker: ignoring invalid exit journal `{}`: {err}",
                path.display()
            );
            None
        }
    }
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

    let active_len = u32::try_from(data.active_jobs.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "too many active sandboxes"))?;
    payload.extend_from_slice(&active_len.to_le_bytes());
    for s in &data.active_jobs {
        payload.extend_from_slice(&s.job_id.to_le_bytes());
        payload.extend_from_slice(&s.request_id);
        payload.extend_from_slice(&s.attempt.0.to_le_bytes());
        payload.extend_from_slice(&s.epoch.0.to_le_bytes());
        payload.extend_from_slice(&s.worker_id.to_le_bytes());
        payload.extend_from_slice(&s.limits.cpu_millis.to_le_bytes());
        payload.extend_from_slice(&s.limits.memory_mib.to_le_bytes());
        payload.extend_from_slice(&s.deadline_unix_ms.to_le_bytes());
        put_path(&mut payload, &s.control_socket_path)?;
        put_path(&mut payload, &s.exit_journal_path)?;
        payload.push(s.runtime as u8);
        payload.push(u8::from(s.is_image_build));
    }

    let completed_len = u32::try_from(data.completed_requests.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "too many completed requests"))?;
    payload.extend_from_slice(&completed_len.to_le_bytes());
    for c in &data.completed_requests {
        payload.extend_from_slice(&c.request_id);
        payload.extend_from_slice(&c.attempt.0.to_le_bytes());
        payload.extend_from_slice(&c.job_id.to_le_bytes());
        payload.extend_from_slice(&c.epoch.0.to_le_bytes());
        payload.extend_from_slice(&c.deadline_unix_ms.to_le_bytes());
        payload.push(c.outcome as u8);
        payload.extend_from_slice(&c.code.to_le_bytes());
        put_str(&mut payload, &c.message)?;
    }

    let outbox_len = u32::try_from(data.exit_outbox.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "too many exit outbox entries"))?;
    payload.extend_from_slice(&outbox_len.to_le_bytes());
    for entry in &data.exit_outbox {
        let encoded = entry
            .record
            .encode()
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        payload.extend_from_slice(&encoded);
        payload.extend_from_slice(&entry.result.to_bytes());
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
    let mut active_jobs = Vec::with_capacity(active_count.min(1024));
    for _ in 0..active_count {
        let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
        let request_id = cur.get_array::<16>()?;
        let attempt = Attempt(cur.get_u32()?);
        let epoch = PlacementEpoch(cur.get_u64()?);
        let worker_id = cur.get_u64()?;
        let cpu_millis = cur.get_u32()?;
        let memory_mib = cur.get_u32()?;
        let deadline_unix_ms = cur.get_u64()?;
        let control_socket_path = cur.get_path()?;
        let exit_journal_path = cur.get_path()?;
        let runtime = JobRuntime::from_u8(cur.get_u8()?)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        let is_image_build = match cur.get_u8()? {
            0 => false,
            1 => true,
            v => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("invalid is_image_build byte {v}"),
                ));
            }
        };
        active_jobs.push(ActiveSandboxRecord {
            job_id,
            request_id,
            attempt,
            epoch,
            worker_id,
            limits: JobLimits {
                cpu_millis,
                memory_mib,
            },
            deadline_unix_ms,
            control_socket_path,
            exit_journal_path,
            runtime,
            is_image_build,
        });
    }

    let completed_count = cur.get_u32()? as usize;
    let mut completed_requests = Vec::with_capacity(completed_count.min(4096));
    for _ in 0..completed_count {
        let request_id = cur.get_array::<16>()?;
        let attempt = Attempt(cur.get_u32()?);
        let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
        let epoch = PlacementEpoch(cur.get_u64()?);
        let deadline_unix_ms = cur.get_u64()?;
        let outcome = match cur.get_u8()? {
            1 => CompletedOutcome::Exited,
            2 => CompletedOutcome::Failed,
            v => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("invalid completed request outcome tag {v}"),
                ));
            }
        };
        let code = i32::from_le_bytes(cur.get_array::<4>()?);
        let message = cur.get_str()?;
        completed_requests.push(CompletedRequestRecord {
            request_id,
            attempt,
            job_id,
            epoch,
            deadline_unix_ms,
            outcome,
            code,
            message,
        });
    }

    let outbox_count = cur.get_u32()? as usize;
    let mut exit_outbox = Vec::with_capacity(outbox_count.min(4096));
    for _ in 0..outbox_count {
        let raw = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
        let record = ExitRecord::decode(&raw)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        let result = BlobId::from_bytes(cur.get_array::<{ BlobId::WIRE_LEN }>()?);
        if !result.is_zero() && result.tag.algorithm().is_err() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid result blob tag in exit outbox",
            ));
        }
        exit_outbox.push(ExitOutboxRecord { record, result });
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
        active_jobs,
        completed_requests,
        exit_outbox,
    })
}

fn put_str(out: &mut Vec<u8>, s: &str) -> io::Result<()> {
    let len = u16::try_from(s.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "journal string too long"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn put_path(out: &mut Vec<u8>, path: &Path) -> io::Result<()> {
    let s = path.to_str().ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidInput, "journal path must be valid UTF-8")
    })?;
    put_str(out, s)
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

    fn get_u8(&mut self) -> io::Result<u8> {
        Ok(self.get_array::<1>()?[0])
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

    fn get_str(&mut self) -> io::Result<String> {
        let len = self.get_u16()? as usize;
        let bytes = self.get_slice(len)?;
        let s = std::str::from_utf8(bytes)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid UTF-8 in journal"))?;
        Ok(s.to_owned())
    }

    fn get_path(&mut self) -> io::Result<PathBuf> {
        Ok(PathBuf::from(self.get_str()?))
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
    use rvisor_protocol::{BlobClass, BlobTag, ExitReason, HashAlgorithm, RECORD_VERSION};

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
    fn second_open_of_a_held_directory_is_refused_until_the_first_is_dropped() {
        let tmp = TempDir::new("rvisor-worker-journal-lock");
        let first = JournalStore::open(tmp.0.clone()).unwrap();

        let started = Instant::now();
        let err = JournalStore::open(tmp.0.clone())
            .err()
            .expect("a held journal directory must not open twice");
        assert!(started.elapsed() >= LOCK_WAIT);
        assert_eq!(err.kind(), ErrorKind::ResourceBusy);
        assert_eq!(
            err.to_string(),
            format!(
                "journal directory `{}` is held by another worker",
                tmp.0.display()
            )
        );

        // The drop unlocks, so a copy of the descriptor, as a forked child holds one until its
        // `exec`, does not keep the lock: the next open's one try takes it.
        let copy = first.lock.try_clone().unwrap();
        drop(first);
        JournalStore::open_with(tmp.0.clone(), || LOCK_WAIT, || ()).unwrap();
        drop(copy);
    }

    #[test]
    fn a_lock_released_at_a_busy_try_does_not_refuse_the_open() {
        let tmp = TempDir::new("rvisor-worker-journal-lock-retry");
        let holder = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(tmp.0.join(LOCK_FILENAME))
            .unwrap();
        holder.lock().unwrap();
        // A clock that each pause moves on by a third of the wait and a little.
        let pauses = std::cell::Cell::new(0u32);
        let waited = || (LOCK_WAIT / 3 + LOCK_PAUSE) * pauses.get();
        let err = JournalStore::open_with(tmp.0.clone(), waited, || pauses.set(pauses.get() + 1))
            .err()
            .expect("a lock held at every try refuses the open");
        assert_eq!(err.kind(), ErrorKind::ResourceBusy);
        assert_eq!(pauses.get(), 3);

        // Unlocked, not dropped: a child another test's thread has forked may hold a copy of
        // this descriptor, and the unlock releases the lock for every copy.
        pauses.set(0);
        JournalStore::open_with(tmp.0.clone(), waited, || {
            pauses.set(pauses.get() + 1);
            holder.unlock().unwrap();
        })
        .unwrap();
        assert_eq!(pauses.get(), 1);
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
            active_jobs: vec![ActiveSandboxRecord {
                job_id: JobId::new(3, 100),
                request_id: [0x11; 16],
                attempt: Attempt(1),
                epoch: PlacementEpoch(5),
                worker_id: 9,
                limits: JobLimits {
                    cpu_millis: 1000,
                    memory_mib: 256,
                },
                deadline_unix_ms: 8_888_888_888,
                control_socket_path: tmp.0.join("s-3-64-5.sock"),
                exit_journal_path: tmp.0.join("s-3-64-5.exit"),
                runtime: JobRuntime::Bare,
                is_image_build: true,
            }],
            completed_requests: vec![
                CompletedRequestRecord {
                    request_id: [0x22; 16],
                    attempt: Attempt(1),
                    job_id: JobId::new(1, 7),
                    epoch: PlacementEpoch(1),
                    deadline_unix_ms: 9_999_999_999,
                    outcome: CompletedOutcome::Exited,
                    code: 0,
                    message: String::new(),
                },
                CompletedRequestRecord {
                    request_id: [0x33; 16],
                    attempt: Attempt(2),
                    job_id: JobId::new(1, 8),
                    epoch: PlacementEpoch(3),
                    deadline_unix_ms: 9_999_999_999,
                    outcome: CompletedOutcome::Failed,
                    code: 77,
                    message: "cold boot failed".into(),
                },
            ],
            exit_outbox: vec![ExitOutboxRecord {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: JobId::new(1, 7),
                    reason: ExitReason::Exited,
                    worker_id: 9,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: 1_700_000_000_000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                result: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                    [0x55; 32],
                ),
            }],
        };

        store.save(&sample).unwrap();
        assert_eq!(store.load().unwrap(), sample);
        let raw = fs::read(tmp.0.join(JOURNAL_FILENAME)).unwrap();
        assert_eq!(raw[4..6], JOURNAL_VERSION.to_le_bytes());

        // Unsupported older journal versions (including v4) are rejected cleanly.
        for bad_ver in [3u16, 4u16] {
            let mut old_ver = raw.clone();
            old_ver[4..6].copy_from_slice(&bad_ver.to_le_bytes());
            fs::write(tmp.0.join(JOURNAL_FILENAME), &old_ver).unwrap();
            let err = store.load().unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("unsupported worker journal version {bad_ver}")),
                "unexpected error for version {bad_ver}: {err}"
            );
        }

        // Corrupt a payload byte and confirm CRC detection rejects it.
        let mut raw = raw;
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        fs::write(tmp.0.join(JOURNAL_FILENAME), &raw).unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn read_exit_journal_rejects_truncated_and_trailing_garbage() {
        let tmp = TempDir::new("rvisor-worker-exit-journal-validate");
        let rec = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: JobId::new(1, 9),
            reason: ExitReason::Exited,
            worker_id: 4,
            epoch: PlacementEpoch(2),
            attempt: Attempt(1),
            exit_code: 7,
            exited_at_unix_ms: 1_700_000_000_123,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let valid_bytes = rec.encode().unwrap();

        let valid_path = tmp.0.join("valid.exit");
        fs::write(&valid_path, valid_bytes).unwrap();
        assert_eq!(read_exit_journal(&valid_path), Some(rec));

        let truncated_path = tmp.0.join("truncated.exit");
        fs::write(&truncated_path, &valid_bytes[..valid_bytes.len() - 1]).unwrap();
        assert_eq!(read_exit_journal(&truncated_path), None);

        let trailing_path = tmp.0.join("trailing.exit");
        let mut with_garbage = valid_bytes.to_vec();
        with_garbage.push(0xFF);
        fs::write(&trailing_path, with_garbage).unwrap();
        assert_eq!(read_exit_journal(&trailing_path), None);

        assert_eq!(read_exit_journal(&tmp.0.join("missing.exit")), None);
    }
}
