use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use super::codec::{encode_record_header, encode_record_header_parts};
use super::{CommitStats, REC_KIND_ENTRY, WAL_RECORD_HEADER_LEN, nanos};
use crate::error::DataError;

/// Maximum buffered byte volume in `GroupCommitQueue` before flushing immediately even during an
/// adaptive coalesce window.
const COALESCE_FLUSH_BYTES: usize = 256 * 1024;
const INITIAL_SETTLE_WAIT: Duration = Duration::from_micros(220);
const IDLE_GAP_WAIT: Duration = Duration::from_micros(120);
const HARD_COALESCE_CAP: Duration = Duration::from_micros(450);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn poisoned_err(err: &str) -> DataError {
    DataError::Io(format!(
        "WAL group-commit committer poisoned after I/O failure, not applied: {err}"
    ))
}

fn outcome_unknown_err(err: &str) -> DataError {
    DataError::Timeout(format!(
        "WAL write or fdatasync failed and the batch is still in the log, outcome unknown: {err}"
    ))
}

struct PendingWrites {
    bytes: Vec<u8>,
    /// Writers buffered in `bytes`. Back-to-back enqueues from one thread count once, so one
    /// connection's burst never reads as company worth waiting for.
    writers: u64,
    last_writer: Option<ThreadId>,
    /// Sync token of the newest enqueued record; bumped by every enqueue.
    next_seq: u64,
    /// Set once a write or sync fails; never cleared until reopen.
    poisoned: Option<String>,
    leader_waiting: bool,
}

struct SyncProgress {
    /// Highest token written and `fdatasync`ed.
    synced_seq: u64,
    /// A leader owns `LeaderIo` and is writing.
    leading: bool,
    /// Compaction is swapping the file; no leader may start.
    paused: bool,
    waiters: u32,
    poisoned: Option<String>,
    synced_at: Instant,
    wakes: u64,
    wake_ns: u64,
    /// Newest token of a failed batch that could not be cut off the file: a restart may
    /// replay every token up to it.
    unknown_seq: u64,
}

struct LeaderIo {
    file: File,
    /// File length after the last successful sync (`None` if it could not be read).
    synced_len: Option<u64>,
    buf: Vec<u8>,
    recent_writers: [u64; 2],
    disjoint_target: u64,
    /// Token covered by the previous round.
    led_seq: u64,
    /// When the previous round completed with records already queued.
    queued_since: Option<Instant>,
    stats: CommitStats,
}

/// Patient leader/follower group commit: the first waiter to find no sync in flight writes and
/// syncs everything pending on its own thread (holding a batch open up to `HARD_COALESCE_CAP`
/// when recent batches show concurrent writers); waiters arriving meanwhile queue and are synced
/// by the next leader. Zero background threads. Lock order: `io` before `pending`; `sync` is
/// never held with either.
pub(super) struct GroupCommitHandle {
    pending: Mutex<PendingWrites>,
    pending_cv: Condvar,
    sync: Mutex<SyncProgress>,
    sync_cv: Condvar,
    io: Mutex<LeaderIo>,
    synced_seq_atomic: AtomicU64,
    pub(super) extra_sync_ns: AtomicU64,
    #[cfg(test)]
    pub(super) panic_in_lead: std::sync::atomic::AtomicBool,
    /// Syncs (batch or repair) still to fail on purpose.
    #[cfg(test)]
    pub(super) fail_syncs: std::sync::atomic::AtomicU32,
}

fn file_len(file: &File) -> Option<u64> {
    file.metadata().ok().map(|m| m.len())
}

/// Cut a failed batch off the file so no restart can replay it. After a failed sync Linux
/// may have dropped the batch's pages or marked them clean, so nothing but the truncation,
/// synced on its own, is relied on.
fn remove_unsynced_file(file: &File, synced_len: Option<u64>) -> std::io::Result<()> {
    let len = synced_len.ok_or_else(|| std::io::Error::other("synced WAL length unknown"))?;
    file.set_len(len)?;
    file.sync_data()
}

#[cfg(test)]
fn injected_failure(fail_syncs: &std::sync::atomic::AtomicU32) -> std::io::Result<()> {
    match fail_syncs.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)) {
        Ok(_) => Err(std::io::Error::other("injected fdatasync failure")),
        Err(_) => Ok(()),
    }
}

impl GroupCommitHandle {
    pub(super) fn new(file: File) -> Self {
        Self {
            pending: Mutex::new(PendingWrites {
                bytes: Vec::with_capacity(64 * 1024),
                writers: 0,
                last_writer: None,
                next_seq: 0,
                poisoned: None,
                leader_waiting: false,
            }),
            pending_cv: Condvar::new(),
            sync: Mutex::new(SyncProgress {
                synced_seq: 0,
                leading: false,
                paused: false,
                waiters: 0,
                poisoned: None,
                synced_at: Instant::now(),
                wakes: 0,
                wake_ns: 0,
                unknown_seq: 0,
            }),
            sync_cv: Condvar::new(),
            io: Mutex::new(LeaderIo {
                synced_len: file_len(&file),
                file,
                buf: Vec::with_capacity(64 * 1024),
                recent_writers: [1, 1],
                disjoint_target: 0,
                led_seq: 0,
                queued_since: None,
                stats: CommitStats::default(),
            }),
            synced_seq_atomic: AtomicU64::new(0),
            extra_sync_ns: AtomicU64::new(0),
            #[cfg(test)]
            panic_in_lead: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_syncs: std::sync::atomic::AtomicU32::new(0),
        }
    }

    fn push(&self, len: usize, encode: impl FnOnce(&mut Vec<u8>)) -> Result<u64, DataError> {
        let me = std::thread::current().id();
        let mut q = lock(&self.pending);
        if let Some(ref err) = q.poisoned {
            return Err(poisoned_err(err));
        }
        q.bytes.reserve(len);
        encode(&mut q.bytes);
        if q.last_writer != Some(me) {
            q.last_writer = Some(me);
            q.writers += 1;
        }
        q.next_seq += 1;
        let seq = q.next_seq;
        let wake = q.leader_waiting;
        drop(q);
        if wake {
            self.pending_cv.notify_one();
        }
        Ok(seq)
    }

    /// Enqueue raw `bytes` and return the token `wait_synced` must wait for.
    #[cfg(test)]
    pub(super) fn enqueue(&self, bytes: &[u8]) -> Result<u64, DataError> {
        self.push(bytes.len(), |buf| buf.extend_from_slice(bytes))
    }

    pub(super) fn enqueue_record(
        &self,
        kind: u8,
        index: u64,
        term: u64,
        payload: &[u8],
    ) -> Result<u64, DataError> {
        self.enqueue_record_parts(kind, index, term, &[], payload)
    }

    pub(super) fn enqueue_record_parts(
        &self,
        kind: u8,
        index: u64,
        term: u64,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<u64, DataError> {
        let hdr = encode_record_header_parts(kind, index, term, prefix, payload);
        let len = WAL_RECORD_HEADER_LEN + prefix.len() + payload.len();
        self.push(len, |buf| {
            buf.extend_from_slice(&hdr);
            buf.extend_from_slice(prefix);
            buf.extend_from_slice(payload);
        })
    }

    /// Encode a contiguous batch of `REC_KIND_ENTRY` records under one lock acquisition.
    pub(super) fn enqueue_records_batch(
        &self,
        first_index: u64,
        term: u64,
        payloads: &[Vec<u8>],
    ) -> Result<u64, DataError> {
        let headers: Vec<_> = payloads
            .iter()
            .zip(first_index..)
            .map(|(p, idx)| encode_record_header(REC_KIND_ENTRY, idx, term, p))
            .collect();
        let len = payloads
            .iter()
            .map(|p| WAL_RECORD_HEADER_LEN + p.len())
            .sum();
        self.push(len, |buf| {
            for (hdr, payload) in headers.iter().zip(payloads) {
                buf.extend_from_slice(hdr);
                buf.extend_from_slice(payload);
            }
        })
    }

    pub(super) fn current_sync_seq(&self) -> Result<u64, DataError> {
        let q = lock(&self.pending);
        match q.poisoned {
            Some(ref err) => Err(poisoned_err(err)),
            None => Ok(q.next_seq),
        }
    }

    #[inline]
    pub(super) fn synced_seq_fast(&self) -> u64 {
        self.synced_seq_atomic.load(Ordering::Acquire)
    }

    pub(super) fn is_synced(&self, target_seq: u64) -> Result<bool, DataError> {
        let s = lock(&self.sync);
        if s.synced_seq >= target_seq {
            return Ok(true);
        }
        match s.poisoned {
            Some(ref err) => Err(if target_seq <= s.unknown_seq {
                outcome_unknown_err(err)
            } else {
                poisoned_err(err)
            }),
            None => Ok(false),
        }
    }

    /// Block until `target_seq` is durable, leading the sync when none is in flight.
    /// Once poisoned, a token synced before stays `Ok(())`; a later one fails with
    /// [`DataError::Timeout`] if a restart may replay it, else with [`DataError::Io`].
    pub(super) fn wait_synced(&self, target_seq: u64) -> Result<(), DataError> {
        if self.synced_seq_fast() >= target_seq {
            return Ok(());
        }
        let mut s = lock(&self.sync);
        loop {
            if s.synced_seq >= target_seq {
                return Ok(());
            }
            if let Some(ref err) = s.poisoned {
                return Err(if target_seq <= s.unknown_seq {
                    outcome_unknown_err(err)
                } else {
                    poisoned_err(err)
                });
            }
            if s.leading || s.paused {
                s = self.wait_sync_cv(s, target_seq);
                continue;
            }
            s.leading = true;
            drop(s);
            let unwind = LeaderUnwind(self);
            let led_seq = self.lead();
            std::mem::forget(unwind);
            s = lock(&self.sync);
            if s.poisoned.is_none() && led_seq < target_seq {
                return Err(DataError::InternalError(format!(
                    "WAL sync token {target_seq} was never issued (latest {led_seq})"
                )));
            }
        }
    }

    fn wait_sync_cv<'a>(
        &self,
        mut s: MutexGuard<'a, SyncProgress>,
        target_seq: u64,
    ) -> MutexGuard<'a, SyncProgress> {
        s.waiters += 1;
        s = self.sync_cv.wait(s).unwrap_or_else(|e| e.into_inner());
        s.waiters -= 1;
        if s.synced_seq >= target_seq {
            s.wakes += 1;
            s.wake_ns += nanos(s.synced_at.elapsed());
        }
        s
    }

    /// Write and sync everything pending; the caller has set `sync.leading`. Returns the newest
    /// token the batch covered.
    fn lead(&self) -> u64 {
        let mut io_guard = lock(&self.io);
        let io = &mut *io_guard;
        if let Some(t) = io.queued_since.take() {
            io.stats.gaps += 1;
            io.stats.gap_ns += nanos(t.elapsed());
        }
        let target = io.recent_writers[0]
            .max(io.recent_writers[1])
            .max(std::mem::take(&mut io.disjoint_target));
        let (seq, writers, mut err) = {
            let mut q = lock(&self.pending);
            if target > 1 && q.writers < target && q.bytes.len() < COALESCE_FLUSH_BYTES {
                let t = Instant::now();
                q = self.coalesce(q, target);
                io.stats.coalesces += 1;
                io.stats.coalesce_ns += nanos(t.elapsed());
            }
            io.buf.clear();
            std::mem::swap(&mut io.buf, &mut q.bytes);
            q.last_writer = None;
            (
                q.next_seq,
                std::mem::take(&mut q.writers),
                q.poisoned.clone(),
            )
        };
        let mut unknown = false;
        if err.is_none() && !io.buf.is_empty() {
            #[cfg(test)]
            if self.panic_in_lead.swap(false, Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
                panic!("injected leader panic");
            }
            let started = Instant::now();
            let res = io.file.write_all(&io.buf).and_then(|()| {
                self.sync_data(&io.file)?;
                let extra = self.extra_sync_ns.load(Ordering::Relaxed);
                if extra > 0 {
                    std::thread::sleep(Duration::from_nanos(extra));
                }
                Ok(())
            });
            let elapsed = started.elapsed();
            io.stats.syncs += 1;
            io.stats.records += seq - io.led_seq;
            io.stats.writers += writers;
            io.stats.sync_ns += nanos(elapsed);
            io.led_seq = seq;
            match res {
                Ok(()) => {
                    if let Some(len) = &mut io.synced_len {
                        *len += io.buf.len() as u64;
                    }
                }
                Err(e) => {
                    err = Some(match self.remove_unsynced(io) {
                        Ok(()) => e.to_string(),
                        Err(repair) => {
                            unknown = true;
                            format!("{e} (cutting the batch off the log failed: {repair})")
                        }
                    });
                }
            }
        }
        io.recent_writers = [io.recent_writers[1], writers.max(1)];
        let arrived = {
            let mut q = lock(&self.pending);
            if let Some(ref msg) = err {
                q.poisoned.get_or_insert_with(|| msg.clone());
            }
            q.writers
        };
        if arrived > 0 {
            io.disjoint_target = writers.saturating_add(arrived);
            io.queued_since = Some(Instant::now());
        }
        drop(io_guard);
        let wake = {
            let mut s = lock(&self.sync);
            match err {
                None => {
                    if seq > s.synced_seq {
                        s.synced_seq = seq;
                        s.synced_at = Instant::now();
                        self.synced_seq_atomic.store(seq, Ordering::Release);
                    }
                }
                Some(msg) => {
                    s.poisoned.get_or_insert(msg);
                    if unknown {
                        s.unknown_seq = seq;
                    }
                }
            }
            s.leading = false;
            s.waiters > 0
        };
        if wake {
            self.sync_cv.notify_all();
        }
        seq
    }

    fn sync_data(&self, file: &File) -> std::io::Result<()> {
        #[cfg(test)]
        injected_failure(&self.fail_syncs)?;
        file.sync_data()
    }

    fn remove_unsynced(&self, io: &LeaderIo) -> std::io::Result<()> {
        #[cfg(test)]
        injected_failure(&self.fail_syncs)?;
        remove_unsynced_file(&io.file, io.synced_len)
    }

    /// Hold the batch open for bounded settle/idle windows (capped at `HARD_COALESCE_CAP`) while
    /// recent batches show more concurrent writers than are queued, so split waves share one
    /// `fdatasync`.
    fn coalesce<'a>(
        &self,
        mut q: MutexGuard<'a, PendingWrites>,
        target: u64,
    ) -> MutexGuard<'a, PendingWrites> {
        let now = Instant::now();
        let hard_deadline = now + HARD_COALESCE_CAP;
        let mut idle_deadline = now + INITIAL_SETTLE_WAIT;
        let mut seen = q.writers;
        q.leader_waiting = true;
        while q.writers < target && q.bytes.len() < COALESCE_FLUSH_BYTES && q.poisoned.is_none() {
            let cur = Instant::now();
            let deadline = hard_deadline.min(idle_deadline);
            if cur >= deadline {
                break;
            }
            let (next, res) = self
                .pending_cv
                .wait_timeout(q, deadline - cur)
                .unwrap_or_else(|e| e.into_inner());
            q = next;
            if q.writers > seen {
                seen = q.writers;
                idle_deadline = Instant::now() + IDLE_GAP_WAIT;
            } else if res.timed_out() {
                break;
            }
        }
        q.leader_waiting = false;
        q
    }

    /// Sync everything queued and stop new leaders while compaction swaps the file.
    /// Caller MUST hold `LocalWalDataLog::inner` so nothing is enqueued meanwhile.
    pub(super) fn pause_and_drain(&self) -> Result<(), DataError> {
        let seq = self.current_sync_seq()?;
        self.wait_synced(seq)
            .map_err(|e| DataError::Io(format!("WAL drain failed: {e}")))?;
        let mut s = lock(&self.sync);
        while s.leading {
            s = self.wait_sync_cv(s, u64::MAX);
        }
        if let Some(ref err) = s.poisoned {
            return Err(DataError::Io(format!("WAL drain failed: {err}")));
        }
        s.paused = true;
        Ok(())
    }

    /// Permanently fail every pending and future sync, then release a paused committer.
    pub(super) fn poison(&self, msg: String) {
        lock(&self.pending).poisoned = Some(msg.clone());
        lock(&self.sync).poisoned = Some(msg);
        self.resume(None);
    }

    /// Let leaders run again, optionally on a freshly compacted file.
    pub(super) fn resume(&self, new_file: Option<File>) {
        if let Some(f) = new_file {
            let mut io = lock(&self.io);
            io.synced_len = file_len(&f);
            io.file = f;
        }
        lock(&self.sync).paused = false;
        self.sync_cv.notify_all();
    }

    pub(super) fn stats(&self) -> CommitStats {
        let mut st = lock(&self.io).stats;
        let s = lock(&self.sync);
        st.wakes = s.wakes;
        st.wake_ns = s.wake_ns;
        st
    }
}

/// Armed around `lead()`: a leader that unwinds poisons the log and hands leadership back, so
/// waiters fail instead of hanging on `leading`.
struct LeaderUnwind<'a>(&'a GroupCommitHandle);

impl Drop for LeaderUnwind<'_> {
    fn drop(&mut self) {
        let gc = self.0;
        gc.poison("WAL group-commit leader panicked".to_string());
        lock(&gc.sync).leading = false;
        gc.sync_cv.notify_all();
    }
}

impl Drop for GroupCommitHandle {
    fn drop(&mut self) {
        let unsynced = !lock(&self.pending).bytes.is_empty();
        if unsynced && lock(&self.sync).poisoned.is_none() {
            self.lead();
        }
    }
}
