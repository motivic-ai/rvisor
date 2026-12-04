//! Lazy bounded change log and incremental watch / long-poll (`Opcode::DictChanges`) for
//! [`super::DictObject`].
//!
//! Unwatched dictionaries keep `change_log: None` and pay a single branch on writes. The first
//! `DictChanges` request activates the log (with `floor_version = current_version`), and
//! `tick_reaper` drops it after `dict_scan_index_idle_ms` (60 s default) of watch inactivity.

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::DictObject;
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{
    BinWriter, DEFAULT_MAX_DICT_CHANGE_LOG, MAX_DATA_FRAME_LEN, MAX_DICT_CHANGES_LIMIT,
};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
use crate::util::FastBuildHasher;

pub(super) struct DictChangeLog {
    /// Minimum `after_version` (with empty `after_key`) for which history is complete.
    /// Requests with `after_version < floor_version` (or `after_version <= floor_version` when
    /// `after_key` is non-empty) receive `reset_required = true`.
    floor_version: u64,
    max_entries: usize,
    /// Ordered index of `(latest_version, key) -> deleted`. Each changed key appears at most once.
    by_ver: BTreeMap<(u64, Arc<[u8]>), bool>,
    /// Reverse index `key -> latest_version` for O(log N) deduplication on repeated key writes.
    key_ver: HashMap<Arc<[u8]>, u64, FastBuildHasher>,
}

impl DictChangeLog {
    pub(super) fn new(floor_version: u64, max_entries: usize) -> Self {
        Self {
            floor_version,
            max_entries: max_entries.max(1),
            by_ver: BTreeMap::new(),
            key_ver: HashMap::with_hasher(FastBuildHasher::new()),
        }
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn floor_version(&self) -> u64 {
        self.floor_version
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.by_ver.len()
    }

    /// Record a mutation for `key` at `version`. Deduplicates repeated writes to the same key so
    /// each key occupies at most one slot at its latest version, and evicts complete oldest
    /// versions when exceeding `max_entries` so watchers never observe silent gaps.
    pub(super) fn record(&mut self, version: u64, key: &[u8], deleted: bool) {
        let key_arc = if let Some((existing_key, old_ver)) = self.key_ver.remove_entry(key) {
            self.by_ver.remove(&(old_ver, Arc::clone(&existing_key)));
            existing_key
        } else {
            Arc::<[u8]>::from(key)
        };
        self.by_ver.insert((version, Arc::clone(&key_arc)), deleted);
        self.key_ver.insert(key_arc, version);

        while self.by_ver.len() > self.max_entries {
            let Some((&(oldest_ver, _), _)) = self.by_ver.first_key_value() else {
                break;
            };
            while let Some((&(v, _), _)) = self.by_ver.first_key_value() {
                if v != oldest_ver {
                    break;
                }
                if let Some(((_, evicted_key), _)) = self.by_ver.pop_first() {
                    self.key_ver.remove(evicted_key.as_ref());
                }
            }
            self.floor_version = self.floor_version.max(oldest_ver);
        }
    }

    /// Reset the log after `clear` or `restore_snapshot` so watchers behind `version` observe
    /// `reset_required = true`.
    pub(super) fn reset_to(&mut self, version: u64) {
        self.by_ver.clear();
        self.key_ver.clear();
        self.floor_version = version;
    }

    /// Check whether a cursor `(after_version, after_key)` requires a full rescan.
    #[inline]
    pub(super) fn requires_reset(
        &self,
        after_version: u64,
        after_key: &[u8],
        current_version: u64,
    ) -> bool {
        if after_version > current_version {
            return true;
        }
        if after_key.is_empty() {
            after_version < self.floor_version
        } else {
            after_version <= self.floor_version
        }
    }
}

fn write_empty_changes_resp(
    out: &mut BinWriter,
    epoch: u64,
    current_version: u64,
    reset_required: bool,
) {
    out.write_u64(epoch);
    out.write_u64(current_version);
    out.write_u8(u8::from(reset_required));
    out.write_u8(1); // done = true
    out.write_u32(0); // count = 0
}

impl DictObject {
    /// Lock-free check for whether the lazy `DictChanges` change log is currently active.
    #[inline]
    pub fn has_change_log(&self) -> bool {
        self.has_change_log.load(Ordering::Acquire)
    }

    /// Locked check for whether the lazy `DictChanges` change log is currently active.
    pub fn has_change_log_locked(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .change_log
            .is_some()
    }

    /// Drop the lazy `DictChanges` change log if it has been idle for at least `idle_ms` and no
    /// watchers are currently parked. Deallocates outside the write lock.
    pub fn drop_change_log_if_idle(&self, now_ms: u64, idle_ms: u64) -> bool {
        if !self.has_change_log.load(Ordering::Acquire) {
            return false;
        }
        let last = self.last_watch_ms.load(Ordering::Acquire);
        if last > now_ms.saturating_add(idle_ms) {
            self.last_watch_ms.fetch_min(now_ms, Ordering::AcqRel);
            return false;
        }
        if now_ms.saturating_sub(last) < idle_ms {
            return false;
        }
        let dropped = {
            let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let last = self.last_watch_ms.load(Ordering::Acquire);
            if now_ms.saturating_sub(last) < idle_ms {
                return false;
            }
            let active_waiters = self
                .wait_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .waiters;
            if active_waiters > 0 {
                return false;
            }
            let old = g.change_log.take();
            if old.is_some() {
                self.has_change_log.store(false, Ordering::Release);
            }
            old
        };
        let did_drop = dropped.is_some();
        drop(dropped);
        did_drop
    }

    /// Activate the lazy change log if not yet installed (using `DEFAULT_MAX_DICT_CHANGE_LOG`).
    fn ensure_change_log(&self, now_ms: u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if g.change_log.is_none() {
            let floor = g.version;
            g.change_log = Some(DictChangeLog::new(floor, DEFAULT_MAX_DICT_CHANGE_LOG));
            self.has_change_log.store(true, Ordering::Release);
        }
        self.last_watch_ms.fetch_max(now_ms, Ordering::AcqRel);
    }

    /// Configure a custom change-log capacity (for unit tests verifying wrap / `reset_required`).
    #[doc(hidden)]
    pub fn set_change_log_capacity_for_test(&self, max_entries: usize) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let floor = g.version;
        g.change_log = Some(DictChangeLog::new(floor, max_entries));
        self.has_change_log.store(true, Ordering::Release);
    }

    /// Incremental watch / long-poll encoding directly into `out` (`Opcode::DictChanges`).
    ///
    /// Returns strictly ordered entries `(version, key)` above `(after_version, after_key)`,
    /// enforcing `MAX_DATA_FRAME_LEN` and deferring spilled blob resolution until after releasing
    /// the dictionary read lock.
    #[allow(clippy::too_many_arguments)]
    pub fn changes_into_writer(
        &self,
        after_version: u64,
        after_key: &[u8],
        limit: u32,
        wait_ms: u32,
        now_ms: u64,
        eval_now_ms: Option<u64>,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.changes_into_writer_inner(
            after_version,
            after_key,
            limit,
            wait_ms,
            now_ms,
            eval_now_ms,
            spiller,
            shutdown,
            cancel,
            None::<fn(&[u8], &[u8]) -> Result<Vec<u8>, DataError>>,
            out,
        )
    }

    /// Incremental watch / long-poll for `OBJ_FLAG_ENCRYPTED` dicts, unsealing each live value
    /// outside the dictionary read lock and enforcing `MAX_DATA_FRAME_LEN` after unsealing.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn changes_into_writer_with_unseal<F>(
        &self,
        after_version: u64,
        after_key: &[u8],
        limit: u32,
        wait_ms: u32,
        now_ms: u64,
        eval_now_ms: Option<u64>,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        unseal: F,
        out: &mut BinWriter,
    ) -> Result<(), DataError>
    where
        F: FnMut(&[u8], &[u8]) -> Result<Vec<u8>, DataError>,
    {
        self.changes_into_writer_inner(
            after_version,
            after_key,
            limit,
            wait_ms,
            now_ms,
            eval_now_ms,
            spiller,
            shutdown,
            cancel,
            Some(unseal),
            out,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn changes_into_writer_inner<F>(
        &self,
        after_version: u64,
        after_key: &[u8],
        limit: u32,
        wait_ms: u32,
        now_ms: u64,
        eval_now_ms: Option<u64>,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
        unseal: Option<F>,
        out: &mut BinWriter,
    ) -> Result<(), DataError>
    where
        F: FnMut(&[u8], &[u8]) -> Result<Vec<u8>, DataError>,
    {
        let is_encrypted = unseal.is_some();
        let lim = if limit == 0 {
            MAX_DICT_CHANGES_LIMIT
        } else {
            limit.min(MAX_DICT_CHANGES_LIMIT)
        } as usize;
        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };
        let max_frame = MAX_DATA_FRAME_LEN as usize;

        struct DeferredChangesPage {
            epoch: u64,
            current_version: u64,
            done: bool,
            entries: Vec<(Vec<u8>, u64, Option<StoredValue>)>,
        }

        let deferred: Option<DeferredChangesPage>;
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Err(DataError::Cancelled("dict changes watch cancelled".into()));
            }

            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let Some(ref cl) = g.change_log else {
                drop(g);
                self.ensure_change_log(now_ms);
                continue;
            };
            self.last_watch_ms.fetch_max(now_ms, Ordering::AcqRel);

            let epoch = g.epoch;
            let current_version = g.version;
            if cl.requires_reset(after_version, after_key, current_version) {
                write_empty_changes_resp(out, epoch, current_version, true);
                return Ok(());
            }

            let eval_now = if g.retention.has_expiring_entries() {
                eval_now_ms
            } else {
                None
            };
            let entries_map = g.store.map();

            // Response header: epoch(8) + current_version(8) + reset(1) + done(1) + count(4) = 22.
            let mut wire_bytes = 22usize;
            let mut selected: Vec<(&[u8], u64, Option<&StoredValue>)> = Vec::new();
            let mut has_more = false;
            let mut single_entry_oversized = false;
            let mut any_spilled = false;

            let lower_bound = if after_key.is_empty() {
                after_version
                    .checked_add(1)
                    .map(|next_v| Bound::Included((next_v, Arc::<[u8]>::from(&[][..]))))
            } else {
                Some(Bound::Excluded((
                    after_version,
                    Arc::<[u8]>::from(after_key),
                )))
            };

            if let Some(lower) = lower_bound {
                for ((ver, key), &logged_deleted) in cl.by_ver.range((lower, Bound::Unbounded)) {
                    if selected.len() == lim {
                        has_more = true;
                        break;
                    }
                    let live_val = if logged_deleted {
                        None
                    } else {
                        entries_map
                            .get(key.as_ref())
                            .filter(|e| e.is_live_at(eval_now))
                            .and_then(|e| e.value.as_ref())
                    };

                    // Entry wire bytes:
                    // key_len(4) + key + version(8) + deleted(1) + opt_val_tag(1)
                    // [+ val_len(4) + val_bytes if live].
                    let entry_wire = match live_val {
                        Some(val) => {
                            let val_len = if is_encrypted {
                                val.byte_len()
                                    .saturating_sub(crate::sealed::ENVELOPE_OVERHEAD)
                            } else {
                                val.byte_len()
                            };
                            18usize.saturating_add(key.len()).saturating_add(val_len)
                        }
                        None => 14usize.saturating_add(key.len()),
                    };
                    if wire_bytes.saturating_add(entry_wire) > max_frame {
                        if selected.is_empty() {
                            single_entry_oversized = true;
                        } else {
                            has_more = true;
                        }
                        break;
                    }
                    wire_bytes += entry_wire;
                    if live_val.is_some_and(StoredValue::is_spilled) {
                        any_spilled = true;
                    }
                    selected.push((key.as_ref(), *ver, live_val));
                }
            }

            if single_entry_oversized {
                write_empty_changes_resp(out, epoch, current_version, true);
                return Ok(());
            }

            if !selected.is_empty() {
                let done = !has_more;
                if !any_spilled && !is_encrypted {
                    out.reserve(wire_bytes);
                    out.write_u64(epoch);
                    out.write_u64(current_version);
                    out.write_u8(0); // reset_required = false
                    out.write_u8(u8::from(done));
                    out.write_u32(selected.len() as u32);
                    for (key, ver, val) in &selected {
                        out.write_bytes(key);
                        out.write_u64(*ver);
                        match val {
                            Some(v) => {
                                out.write_u8(0); // deleted = false
                                out.write_u8(1); // opt_bytes present
                                if let Some(slice) = v.as_inline_slice() {
                                    out.write_bytes(slice);
                                }
                            }
                            None => {
                                out.write_u8(1); // deleted = true
                                out.write_u8(0); // opt_bytes absent
                            }
                        }
                    }
                    return Ok(());
                }

                let mut snap = Vec::with_capacity(selected.len());
                for (key, ver, val) in selected {
                    snap.push((key.to_vec(), ver, val.cloned()));
                }
                deferred = Some(DeferredChangesPage {
                    epoch,
                    current_version,
                    done,
                    entries: snap,
                });
                break;
            }

            // No changes available yet. Park if `wait_ms > 0` and not shutting down / closed.
            let Some(dl) = deadline else {
                write_empty_changes_resp(out, epoch, current_version, false);
                return Ok(());
            };
            if shutdown.load(Ordering::Relaxed) {
                write_empty_changes_resp(out, epoch, current_version, false);
                return Ok(());
            }
            let seen_seq = self.wait_seq.load(Ordering::Acquire);
            drop(g);

            let mut w = self.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
            if w.closed || shutdown.load(Ordering::Relaxed) {
                drop(w);
                let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
                write_empty_changes_resp(out, g.epoch, g.version, false);
                return Ok(());
            }
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Err(DataError::Cancelled("dict changes watch cancelled".into()));
            }
            if w.seq != seen_seq {
                // A mutation occurred between releasing `inner.read()` and locking `wait_mu`.
                continue;
            }
            let now = Instant::now();
            if now >= dl {
                drop(w);
                let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
                write_empty_changes_resp(out, g.epoch, g.version, false);
                return Ok(());
            }
            w.waiters += 1;
            let (mut next_w, _) = self
                .wait_cv
                .wait_timeout(w, dl.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            next_w.waiters -= 1;
            let closed = next_w.closed;
            drop(next_w);

            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Err(DataError::Cancelled("dict changes watch cancelled".into()));
            }
            if closed || shutdown.load(Ordering::Relaxed) {
                let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
                write_empty_changes_resp(out, g.epoch, g.version, false);
                return Ok(());
            }
        }

        if let Some(page) = deferred {
            if let Some(mut unseal_fn) = unseal {
                let mut unsealed = Vec::with_capacity(page.entries.len());
                let mut wire_bytes = 22usize;
                let mut done = page.done;
                for (key, ver, val) in page.entries {
                    let pt = match val {
                        Some(v) => {
                            let decrypted = if let Some(slice) = v.as_inline_slice() {
                                unseal_fn(&key, slice)?
                            } else {
                                let ct = spiller.resolve_to_vec(&v)?;
                                unseal_fn(&key, &ct)?
                            };
                            Some(decrypted)
                        }
                        None => None,
                    };
                    let entry_wire = match &pt {
                        Some(bytes) => 18usize
                            .saturating_add(key.len())
                            .saturating_add(bytes.len()),
                        None => 14usize.saturating_add(key.len()),
                    };
                    if wire_bytes.saturating_add(entry_wire) > max_frame {
                        if unsealed.is_empty() {
                            write_empty_changes_resp(out, page.epoch, page.current_version, true);
                            return Ok(());
                        }
                        done = false;
                        break;
                    }
                    wire_bytes += entry_wire;
                    unsealed.push((key, ver, pt));
                }
                out.reserve(wire_bytes);
                out.write_u64(page.epoch);
                out.write_u64(page.current_version);
                out.write_u8(0); // reset_required = false
                out.write_u8(u8::from(done));
                out.write_u32(unsealed.len() as u32);
                for (key, ver, pt) in &unsealed {
                    out.write_bytes(key);
                    out.write_u64(*ver);
                    match pt {
                        Some(bytes) => {
                            out.write_u8(0); // deleted = false
                            out.write_u8(1); // opt_bytes present
                            out.write_bytes(bytes);
                        }
                        None => {
                            out.write_u8(1); // deleted = true
                            out.write_u8(0); // opt_bytes absent
                        }
                    }
                }
            } else {
                out.write_u64(page.epoch);
                out.write_u64(page.current_version);
                out.write_u8(0); // reset_required = false
                out.write_u8(u8::from(page.done));
                out.write_u32(page.entries.len() as u32);
                for (key, ver, val) in page.entries {
                    out.write_bytes(&key);
                    out.write_u64(ver);
                    match val {
                        Some(v) => {
                            out.write_u8(0); // deleted = false
                            out.write_u8(1); // opt_bytes present
                            spiller.write_resolved_bytes(&v, out)?;
                        }
                        None => {
                            out.write_u8(1); // deleted = true
                            out.write_u8(0); // opt_bytes absent
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "changes_test.rs"]
mod tests;
