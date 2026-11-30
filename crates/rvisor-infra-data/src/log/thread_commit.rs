//! The dedicated committer thread that did every WAL write and `fdatasync` before leader/follower
//! group commit (`RVISOR_DATA_WAL_COMMIT=thread`), kept as the benchmark control. Changed from
//! `00f8b00` only by counters, an unwind guard, and the review fixes leader/follower got: a token
//! synced before the log was poisoned stays `Ok` (`wait_synced`, `is_synced`), and an unissued
//! token is an error.

use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    COALESCE_FLUSH_BYTES, CommitStats, HARD_COALESCE_CAP, IDLE_GAP_WAIT, INITIAL_SETTLE_WAIT,
    REC_KIND_ENTRY, WAL_RECORD_HEADER_LEN, encode_record_header, encode_record_header_parts,
    file_len, lock, nanos, outcome_unknown_err, poisoned_err, remove_unsynced_file,
};
use crate::error::DataError;

struct GroupCommitEnqueueState {
    pending_bytes: Vec<u8>,
    /// Number of distinct writer enqueue calls currently buffered in `pending_bytes`.
    pending_enqueues: u64,
    /// Monotonic sequence incremented on EVERY `enqueue()` (entries, term advances, markers).
    next_sync_seq: u64,
    /// Permanent poison error once `write_all` or `sync_data` fails; never cleared until reopen.
    poisoned_error: Option<String>,
    stop: bool,
    pause_requested: bool,
    paused: bool,
    replacement_file: Option<File>,
}

struct GroupCommitSyncState {
    /// Highest `sync_seq` durably written + `fdatasync`ed to disk.
    synced_seq: u64,
    synced_at: Instant,
    wakes: u64,
    wake_ns: u64,
    poisoned_error: Option<String>,
    /// Newest token of a failed batch that could not be cut off the file: a restart may
    /// replay every token up to it.
    unknown_seq: u64,
    stop: bool,
    paused: bool,
}

/// Decoupled enqueue vs sync-waiter mutexes so woken writers exiting `synced_cv.wait()` NEVER
/// contend on the same mutex as newly arriving writers calling `enqueue_record()` or the
/// committer sleeping on `commit_cv.wait_timeout()`. Never nested (deadlock-free by construction).
struct GroupCommitShared {
    enqueue_mu: Mutex<GroupCommitEnqueueState>,
    commit_cv: Condvar,
    sync_mu: Mutex<GroupCommitSyncState>,
    synced_cv: Condvar,
    synced_seq_atomic: AtomicU64,
    /// Newest token issued; read only to reject a token that was never issued.
    issued_seq_atomic: AtomicU64,
    poisoned_atomic: AtomicBool,
    stats: Mutex<CommitStats>,
    extra_sync_ns: AtomicU64,
    #[cfg(test)]
    panic_in_commit: AtomicBool,
    /// Syncs (batch or repair) still to fail on purpose.
    #[cfg(test)]
    fail_syncs: std::sync::atomic::AtomicU32,
}

impl GroupCommitShared {
    fn sync_data(&self, file: &File) -> std::io::Result<()> {
        #[cfg(test)]
        super::injected_failure(&self.fail_syncs)?;
        file.sync_data()
    }

    fn remove_unsynced(&self, file: &File, synced_len: Option<u64>) -> std::io::Result<()> {
        #[cfg(test)]
        super::injected_failure(&self.fail_syncs)?;
        remove_unsynced_file(file, synced_len)
    }

    fn poison(&self, msg: String) {
        lock(&self.enqueue_mu).poisoned_error = Some(msg.clone());
        {
            let mut s = lock(&self.sync_mu);
            s.poisoned_error = Some(msg);
            self.poisoned_atomic.store(true, Ordering::Release);
        }
        self.synced_cv.notify_all();
    }
}

/// Armed for the committer thread's life: a committer that unwinds poisons the log so waiters
/// fail instead of hanging.
struct CommitterUnwind<'a>(&'a GroupCommitShared);

impl Drop for CommitterUnwind<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0
                .poison("WAL group-commit committer panicked".to_string());
        }
    }
}

pub(super) struct ThreadGroupCommit {
    shared: Arc<GroupCommitShared>,
    thread: Option<JoinHandle<()>>,
}

impl ThreadGroupCommit {
    pub(super) fn spawn(mut file: File) -> Self {
        let shared = Arc::new(GroupCommitShared {
            enqueue_mu: Mutex::new(GroupCommitEnqueueState {
                pending_bytes: Vec::with_capacity(64 * 1024),
                pending_enqueues: 0,
                next_sync_seq: 0,
                poisoned_error: None,
                stop: false,
                pause_requested: false,
                paused: false,
                replacement_file: None,
            }),
            commit_cv: Condvar::new(),
            sync_mu: Mutex::new(GroupCommitSyncState {
                synced_seq: 0,
                synced_at: Instant::now(),
                wakes: 0,
                wake_ns: 0,
                poisoned_error: None,
                unknown_seq: 0,
                stop: false,
                paused: false,
            }),
            synced_cv: Condvar::new(),
            synced_seq_atomic: AtomicU64::new(0),
            issued_seq_atomic: AtomicU64::new(0),
            extra_sync_ns: AtomicU64::new(0),
            poisoned_atomic: AtomicBool::new(false),
            stats: Mutex::new(CommitStats::default()),
            #[cfg(test)]
            panic_in_commit: AtomicBool::new(false),
            #[cfg(test)]
            fail_syncs: std::sync::atomic::AtomicU32::new(0),
        });
        let bg = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rvisor-data-wal-gc".into())
            .spawn(move || {
                let _unwind = CommitterUnwind(&bg);
                let mut synced_len = file_len(&file);
                let mut local_buf = Vec::with_capacity(64 * 1024);
                let mut recent_enqueues = [1u64, 1u64];
                let mut disjoint_target = 0u64;
                let mut queued_since: Option<Instant> = None;
                let mut last_seq = 0u64;
                loop {
                    let mut coalesce_ns = 0u64;
                    let mut gap_ns = None;
                    let (batch_seq, batch_enqueues, should_stop) = {
                        let mut q = bg.enqueue_mu.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(new_file) = q.replacement_file.take() {
                                synced_len = file_len(&new_file);
                                file = new_file;
                            }
                            if q.poisoned_error.is_some() {
                                // Permanently poisoned: never write or advance synced_seq again.
                                if q.pause_requested && !q.paused {
                                    q.paused = true;
                                    drop(q);
                                    {
                                        let mut s =
                                            bg.sync_mu.lock().unwrap_or_else(|e| e.into_inner());
                                        s.paused = true;
                                    }
                                    bg.synced_cv.notify_all();
                                    q = bg.enqueue_mu.lock().unwrap_or_else(|e| e.into_inner());
                                    continue;
                                }
                                if q.stop {
                                    break (None, 0, true);
                                }
                                q = bg.commit_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if q.paused && q.pause_requested {
                                // Stay paused until resume() installs the replacement file and
                                // clears pause_requested; never drain pending_bytes while paused.
                                if q.stop {
                                    break (None, 0, true);
                                }
                                q = bg.commit_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if !q.pending_bytes.is_empty() {
                                if let Some(t) = queued_since.take() {
                                    gap_ns = Some(nanos(t.elapsed()));
                                }
                                // Self-synchronizing disjoint-wave group-commit coalescing:
                                // - Single-writer `1c P=1` (`target <= 1`): ZERO delay.
                                // - Multi-writer (`target > 1`): wait up to bounded settle/idle
                                //   windows until `pending_enqueues >= target` or
                                //   `COALESCE_FLUSH_BYTES` is reached, merging concurrent writers
                                //   and any split waves into 1 single `fdatasync`.
                                let peak_recent = recent_enqueues[0].max(recent_enqueues[1]);
                                let target = peak_recent.max(disjoint_target);
                                disjoint_target = 0;
                                if target > 1
                                    && q.pending_enqueues < target
                                    && q.pending_bytes.len() < COALESCE_FLUSH_BYTES
                                    && !q.pause_requested
                                    && !q.stop
                                {
                                    let now = Instant::now();
                                    let hard_deadline = now + HARD_COALESCE_CAP;
                                    let mut idle_deadline = now + INITIAL_SETTLE_WAIT;
                                    let mut seen_enq = q.pending_enqueues;
                                    while q.pending_enqueues < target
                                        && q.pending_bytes.len() < COALESCE_FLUSH_BYTES
                                        && !q.pause_requested
                                        && !q.stop
                                        && q.poisoned_error.is_none()
                                    {
                                        let cur = Instant::now();
                                        let deadline = hard_deadline.min(idle_deadline);
                                        if cur >= deadline {
                                            break;
                                        }
                                        let (next_q, wait_res) = bg
                                            .commit_cv
                                            .wait_timeout(
                                                q,
                                                deadline.saturating_duration_since(cur),
                                            )
                                            .unwrap_or_else(|e| e.into_inner());
                                        q = next_q;
                                        if q.pending_enqueues > seen_enq {
                                            seen_enq = q.pending_enqueues;
                                            idle_deadline = Instant::now() + IDLE_GAP_WAIT;
                                        } else if wait_res.timed_out() {
                                            break;
                                        }
                                    }
                                    coalesce_ns = nanos(now.elapsed()).max(1);
                                    if q.poisoned_error.is_some() {
                                        continue;
                                    }
                                }
                                local_buf.clear();
                                std::mem::swap(&mut local_buf, &mut q.pending_bytes);
                                let enq = q.pending_enqueues.max(1);
                                q.pending_enqueues = 0;
                                let seq = q.next_sync_seq;
                                break (Some(seq), enq, false);
                            }
                            if q.pause_requested {
                                q.paused = true;
                                drop(q);
                                {
                                    let mut s =
                                        bg.sync_mu.lock().unwrap_or_else(|e| e.into_inner());
                                    s.paused = true;
                                }
                                bg.synced_cv.notify_all();
                                q = bg.enqueue_mu.lock().unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if q.stop {
                                break (None, 0, true);
                            }
                            q = bg.commit_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };

                    if should_stop {
                        break;
                    }

                    if let Some(seq) = batch_seq {
                        #[cfg(test)]
                        if bg.panic_in_commit.swap(false, Ordering::Relaxed) {
                            thread::sleep(std::time::Duration::from_millis(20));
                            panic!("injected committer panic");
                        }
                        let started = Instant::now();
                        let res = file.write_all(&local_buf).and_then(|()| {
                            bg.sync_data(&file)?;
                            let extra = bg.extra_sync_ns.load(Ordering::Relaxed);
                            if extra > 0 {
                                thread::sleep(Duration::from_nanos(extra));
                            }
                            Ok(())
                        });
                        let sync_ns = nanos(started.elapsed());
                        recent_enqueues = [recent_enqueues[1], batch_enqueues];

                        // Sample `pending_enqueues` under `enqueue_mu` BEFORE releasing
                        // `synced_seq` and waking `batch_enqueues` writers: any writers already
                        // queued here are strictly disjoint from `batch_enqueues`!
                        let mut unknown = false;
                        let err_msg = match res {
                            Ok(()) => {
                                if let Some(len) = &mut synced_len {
                                    *len += local_buf.len() as u64;
                                }
                                None
                            }
                            Err(e) => Some(match bg.remove_unsynced(&file, synced_len) {
                                Ok(()) => e.to_string(),
                                Err(repair) => {
                                    unknown = true;
                                    format!("{e} (cutting the batch off the log failed: {repair})")
                                }
                            }),
                        };
                        let arrived_during_sync = {
                            let mut q = bg.enqueue_mu.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(ref msg) = err_msg {
                                q.poisoned_error = Some(msg.clone());
                            }
                            q.pending_enqueues
                        };
                        if arrived_during_sync > 0 {
                            disjoint_target = batch_enqueues.saturating_add(arrived_during_sync);
                            queued_since = Some(Instant::now());
                        }
                        {
                            let mut st = lock(&bg.stats);
                            st.syncs += 1;
                            st.records += seq - last_seq;
                            st.writers += batch_enqueues;
                            st.sync_ns += sync_ns;
                            if coalesce_ns > 0 {
                                st.coalesces += 1;
                                st.coalesce_ns += coalesce_ns;
                            }
                            if let Some(g) = gap_ns {
                                st.gaps += 1;
                                st.gap_ns += g;
                            }
                        }
                        last_seq = seq;
                        {
                            let mut s = bg.sync_mu.lock().unwrap_or_else(|e| e.into_inner());
                            match err_msg {
                                None => {
                                    if seq > s.synced_seq {
                                        s.synced_seq = seq;
                                        s.synced_at = Instant::now();
                                        bg.synced_seq_atomic.store(seq, Ordering::Release);
                                    }
                                }
                                Some(msg) => {
                                    s.poisoned_error.get_or_insert(msg);
                                    if unknown {
                                        s.unknown_seq = seq;
                                    }
                                    bg.poisoned_atomic.store(true, Ordering::Release);
                                }
                            }
                        }
                        bg.synced_cv.notify_all();
                    }
                }
            })
            .expect("spawn data WAL group-commit thread");

        Self {
            shared,
            thread: Some(thread),
        }
    }

    #[cfg(test)]
    pub(super) fn enqueue(&self, bytes: &[u8]) -> Result<u64, DataError> {
        let mut q = lock(&self.shared.enqueue_mu);
        if let Some(ref err) = q.poisoned_error {
            return Err(super::poisoned_err(err));
        }
        q.pending_bytes.extend_from_slice(bytes);
        q.pending_enqueues += 1;
        q.next_sync_seq += 1;
        let seq = q.next_sync_seq;
        self.shared.issued_seq_atomic.store(seq, Ordering::Relaxed);
        drop(q);
        self.shared.commit_cv.notify_one();
        Ok(seq)
    }

    #[cfg(test)]
    pub(super) fn panic_next_commit(&self) {
        self.shared.panic_in_commit.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn fail_next_syncs(&self, n: u32) {
        self.shared.fail_syncs.store(n, Ordering::Relaxed);
    }

    /// Encode one prefixed record directly into `pending_bytes` (zero intermediate allocation).
    pub(super) fn enqueue_record_parts(
        &self,
        kind: u8,
        index: u64,
        term: u64,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<u64, DataError> {
        let hdr = encode_record_header_parts(kind, index, term, prefix, payload);
        let mut q = self
            .shared
            .enqueue_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = q.poisoned_error {
            return Err(poisoned_err(err));
        }
        if q.stop {
            return Err(DataError::Draining(
                "WAL group-commit committer stopped".into(),
            ));
        }
        q.pending_bytes
            .reserve(WAL_RECORD_HEADER_LEN + prefix.len() + payload.len());
        q.pending_bytes.extend_from_slice(&hdr);
        if !prefix.is_empty() {
            q.pending_bytes.extend_from_slice(prefix);
        }
        q.pending_bytes.extend_from_slice(payload);
        q.pending_enqueues += 1;
        q.next_sync_seq += 1;
        let seq = q.next_sync_seq;
        self.shared.issued_seq_atomic.store(seq, Ordering::Relaxed);
        drop(q);
        self.shared.commit_cv.notify_one();
        Ok(seq)
    }

    /// Encode a contiguous batch of `REC_KIND_ENTRY` records directly into `pending_bytes` under
    /// one lock acquisition and one committer wake-up.
    pub(super) fn enqueue_records_batch(
        &self,
        first_index: u64,
        term: u64,
        payloads: &[Vec<u8>],
    ) -> Result<u64, DataError> {
        let mut headers = Vec::with_capacity(payloads.len());
        let mut total_bytes = 0usize;
        for (i, payload) in payloads.iter().enumerate() {
            let idx = first_index + i as u64;
            headers.push(encode_record_header(REC_KIND_ENTRY, idx, term, payload));
            total_bytes += WAL_RECORD_HEADER_LEN + payload.len();
        }
        let mut q = self
            .shared
            .enqueue_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = q.poisoned_error {
            return Err(poisoned_err(err));
        }
        if q.stop {
            return Err(DataError::Draining(
                "WAL group-commit committer stopped".into(),
            ));
        }
        q.pending_bytes.reserve(total_bytes);
        for (hdr, payload) in headers.iter().zip(payloads.iter()) {
            q.pending_bytes.extend_from_slice(hdr);
            q.pending_bytes.extend_from_slice(payload);
        }
        q.pending_enqueues += 1;
        q.next_sync_seq += 1;
        let seq = q.next_sync_seq;
        self.shared.issued_seq_atomic.store(seq, Ordering::Relaxed);
        drop(q);
        self.shared.commit_cv.notify_one();
        Ok(seq)
    }

    /// Return the latest enqueued `sync_seq` (for `flush()`).
    pub(super) fn current_sync_seq(&self) -> Result<u64, DataError> {
        let q = self
            .shared
            .enqueue_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = q.poisoned_error {
            return Err(poisoned_err(err));
        }
        Ok(q.next_sync_seq)
    }

    /// Lock-free read of the highest durably synced `sync_seq` (`0` if none yet).
    #[inline]
    pub(super) fn synced_seq_fast(&self) -> u64 {
        self.shared.synced_seq_atomic.load(Ordering::Acquire)
    }

    /// Non-blocking check whether `synced_seq >= target_seq`.
    pub(super) fn is_synced(&self, target_seq: u64) -> Result<bool, DataError> {
        if self.shared.synced_seq_atomic.load(Ordering::Acquire) >= target_seq {
            return Ok(true);
        }
        let s = self
            .shared
            .sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if s.synced_seq >= target_seq {
            return Ok(true);
        }
        if let Some(ref err) = s.poisoned_error {
            return Err(if target_seq <= s.unknown_seq {
                outcome_unknown_err(err)
            } else {
                poisoned_err(err)
            });
        }
        Ok(false)
    }

    /// Block until `synced_seq >= target_seq`.
    /// Once poisoned, a token synced before stays `Ok(())`; a later one fails with
    /// [`DataError::Timeout`] if a restart may replay it, else with [`DataError::Io`].
    pub(super) fn wait_synced(&self, target_seq: u64) -> Result<(), DataError> {
        if self.shared.synced_seq_atomic.load(Ordering::Acquire) >= target_seq {
            return Ok(());
        }
        let issued = self.shared.issued_seq_atomic.load(Ordering::Relaxed);
        if target_seq > issued {
            return Err(DataError::InternalError(format!(
                "WAL sync token {target_seq} was never issued (latest {issued})"
            )));
        }
        let mut s = self
            .shared
            .sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while s.synced_seq < target_seq && s.poisoned_error.is_none() && !s.stop {
            s = self
                .shared
                .synced_cv
                .wait(s)
                .unwrap_or_else(|e| e.into_inner());
            if s.synced_seq >= target_seq {
                s.wakes += 1;
                s.wake_ns += nanos(s.synced_at.elapsed());
            }
        }
        if s.synced_seq >= target_seq {
            return Ok(());
        }
        if let Some(ref err) = s.poisoned_error {
            return Err(if target_seq <= s.unknown_seq {
                outcome_unknown_err(err)
            } else {
                poisoned_err(err)
            });
        }
        Err(DataError::Draining(
            "WAL group-commit thread stopped before fsync completed".into(),
        ))
    }

    /// Flush all queued bytes and pause the committer thread while compacting/swapping the file.
    /// Caller MUST hold `LocalWalDataLog::inner` so no concurrent `enqueue` occurs while draining.
    pub(super) fn pause_and_drain(&self) -> Result<(), DataError> {
        {
            let mut q = self
                .shared
                .enqueue_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref err) = q.poisoned_error {
                return Err(DataError::Io(format!("WAL committer poisoned: {err}")));
            }
            if q.stop {
                return Err(DataError::Draining("WAL committer stopped".into()));
            }
            q.pause_requested = true;
        }
        self.shared.commit_cv.notify_one();

        let err_outcome = {
            let mut s = self
                .shared
                .sync_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while !s.paused && s.poisoned_error.is_none() && !s.stop {
                s = self
                    .shared
                    .synced_cv
                    .wait(s)
                    .unwrap_or_else(|e| e.into_inner());
            }
            if let Some(err) = s.poisoned_error.clone() {
                s.paused = false;
                Some(DataError::Io(format!("WAL drain failed: {err}")))
            } else if s.stop {
                s.paused = false;
                Some(DataError::Draining(
                    "WAL committer stopped during compaction drain".into(),
                ))
            } else {
                None
            }
        };
        if let Some(err) = err_outcome {
            {
                let mut q = self
                    .shared
                    .enqueue_mu
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                q.pause_requested = false;
                q.paused = false;
            }
            self.shared.commit_cv.notify_one();
            return Err(err);
        }
        Ok(())
    }

    /// Permanently fail every pending and future sync, then release a paused committer.
    pub(super) fn poison(&self, msg: String) {
        self.shared.poison(msg);
        self.resume(None);
    }

    /// Resume the committer thread, optionally installing a freshly compacted file handle.
    pub(super) fn resume(&self, new_file: Option<File>) {
        {
            let mut s = self
                .shared
                .sync_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            s.paused = false;
        }
        {
            let mut q = self
                .shared
                .enqueue_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(f) = new_file {
                q.replacement_file = Some(f);
            }
            q.pause_requested = false;
            q.paused = false;
        }
        self.shared.commit_cv.notify_one();
    }

    pub(super) fn extra_sync_ns(&self) -> &AtomicU64 {
        &self.shared.extra_sync_ns
    }

    pub(super) fn stats(&self) -> CommitStats {
        let mut st = *lock(&self.shared.stats);
        let s = lock(&self.shared.sync_mu);
        st.wakes = s.wakes;
        st.wake_ns = s.wake_ns;
        st
    }
}

impl Drop for ThreadGroupCommit {
    fn drop(&mut self) {
        {
            let mut q = self
                .shared
                .enqueue_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            q.pause_requested = false;
            q.paused = false;
            q.stop = true;
        }
        {
            let mut s = self
                .shared
                .sync_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            s.stop = true;
        }
        self.shared.commit_cv.notify_all();
        self.shared.synced_cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
