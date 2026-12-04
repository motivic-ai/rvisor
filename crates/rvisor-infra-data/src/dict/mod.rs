//! High-throughput `Dict` primitive with per-object `RwLock`, zero-dependency fast keyed hashing,
//! optimistic concurrency transactions (`DictTx`), CAS, incremental watch (`DictChanges`),
//! bounded capacity / deterministic TTL retention, and LWW-Element-Map CRDT cross-region merge.

mod changes;
mod crdt;
mod debit;
#[cfg(test)]
mod debit_test;
mod ops;
mod retention;
mod scan;
mod snapshot;
mod store;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, RwLock};

use rvisor_blob::BlobId;

use changes::DictChangeLog;
pub use debit::DEFAULT_MAX_DEBIT_DEDUP_ENTRIES;
use debit::DebitDedupLog;
use retention::DictRetention;
pub use snapshot::FrozenDict;
use store::DictStore;

use crate::catalog::StoredValue;
use crate::error::DataError;
use crate::proto::Consistency;
use crate::service::MutationCheck;
use crate::util::FastBuildHasher;

/// Default idle period before a dictionary drops its derived ordered `DictScan` key index
/// or lazy `DictChanges` change log (60 s).
pub const DEFAULT_DICT_SCAN_INDEX_IDLE_MS: u64 = 60_000;

/// Maximum key-set transitions buffered during an out-of-lock scan index build before it falls
/// back to a build under the write lock.
const MAX_SCAN_BUILD_OPS: usize = 500_000;

/// Pre-spilled write item for atomic `DictTx` execution and WAL replay.
#[derive(Clone, Debug)]
pub enum PreparedDictTxWrite {
    Put(Vec<u8>, StoredValue),
    Delete(Vec<u8>),
}

/// Outcome of validating a `DictCas` precondition without mutating the dictionary.
#[derive(Clone, Debug)]
pub enum DictCasPreview {
    Match,
    Mismatch {
        version: u64,
        current: Option<Vec<u8>>,
    },
}

/// Inspection counters for a dictionary's derived `DictScan` ordered key index.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DictScanIndexStats {
    pub has_index: bool,
    pub index_len: usize,
    pub builds: u64,
    pub drops: u64,
    pub indexed_scans: u64,
    pub index_mutations: u64,
    pub last_keys_examined: u64,
}

#[derive(Clone, Debug)]
struct DictEntry {
    /// `None` represents a CRDT tombstone.
    value: Option<StoredValue>,
    version: u64,
    hlc_ms: u64,
    logical: u32,
    region_id: u32,
    /// Absolute expiry timestamp in unix ms (`0` = never expires).
    expires_at_ms: u64,
}

impl DictEntry {
    #[inline]
    fn lww_key(&self) -> (u64, u32, u32) {
        (self.hlc_ms, self.logical, self.region_id)
    }

    #[inline]
    fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms != 0 && self.expires_at_ms <= now_ms
    }

    #[inline]
    fn is_live_at(&self, eval_now_ms: Option<u64>) -> bool {
        self.value.is_some() && !eval_now_ms.is_some_and(|now| self.is_expired(now))
    }
}

#[derive(Default)]
struct DictWaitState {
    seq: u64,
    waiters: usize,
    closed: bool,
}

struct DictInner {
    consistency: Consistency,
    region_id: u32,
    /// Replicated non-zero dict epoch derived deterministically from `read_token` on create and
    /// persisted in `RVDS` v6 snapshots.
    epoch: u64,
    version: u64,
    last_hlc_ms: u64,
    last_logical: u32,
    /// Monotonic generation incremented on every local Regional mutation so concurrent writes
    /// during cross-region `SyncDictDelta` RPCs are never cleared prematurely.
    dirty_gen: u64,
    store: DictStore,
    dirty_keys: HashMap<Vec<u8>, u64, FastBuildHasher>,
    debit_dedup: Option<DebitDedupLog>,
    /// Optional bounded capacity (`max_entries`) and deterministic per-entry TTL (`default_ttl_ms`).
    retention: DictRetention,
    /// Lazily activated bounded change log for `DictChanges` watchers (`None` when unwatched).
    change_log: Option<DictChangeLog>,
}

impl DictInner {
    fn next_hlc(&mut self, now_ms: u64) -> (u64, u32) {
        if now_ms > self.last_hlc_ms {
            self.last_hlc_ms = now_ms;
            self.last_logical = 0;
        } else {
            self.last_logical = self.last_logical.saturating_add(1);
        }
        (self.last_hlc_ms, self.last_logical)
    }

    fn bump_version(&mut self) -> u64 {
        self.version += 1;
        self.version
    }

    #[inline]
    fn live_len_at(&self, eval_now_ms: Option<u64>) -> u64 {
        let raw = self.store.live_len();
        match eval_now_ms {
            Some(now_ms) if self.retention.has_expiring_entries() => {
                raw.saturating_sub(self.retention.count_expired_at(now_ms))
            }
            _ => raw,
        }
    }

    /// Deterministically remove up to `max_keys` entries with `expires_at_ms <= now_ms`.
    fn sweep_expired_bounded(
        &mut self,
        now_ms: u64,
        max_keys: usize,
        version: u64,
        hlc: (u64, u32),
    ) -> usize {
        if !self.retention.has_expiring_entries() || max_keys == 0 {
            return 0;
        }
        let mut swept = 0usize;
        while swept < max_keys
            && let Some((_exp, key)) = self.retention.pop_next_expired(now_ms)
        {
            let tombstone = (self.consistency == Consistency::Regional).then_some(DictEntry {
                value: None,
                version,
                hlc_ms: hlc.0,
                logical: hlc.1,
                region_id: self.region_id,
                expires_at_ms: 0,
            });
            if let Some((old_ver, _old_exp)) = self.store.delete_key(key.as_ref(), tombstone) {
                self.retention.remove_fifo(old_ver, key.as_ref());
                if self.consistency == Consistency::Regional {
                    self.dirty_gen += 1;
                    let write_gen = self.dirty_gen;
                    self.dirty_keys.insert(key.to_vec(), write_gen);
                }
                if let Some(ref mut cl) = self.change_log {
                    cl.record(version, key.as_ref(), true);
                }
                swept += 1;
            }
        }
        swept
    }

    fn sweep_expired(&mut self, now_ms: u64, version: u64, hlc: (u64, u32)) -> usize {
        self.sweep_expired_bounded(now_ms, usize::MAX, version, hlc)
    }

    /// Deterministically evict oldest live entries by ascending `(version, key)` until
    /// `live_len <= max_entries`.
    fn evict_for_capacity(&mut self, version: u64, hlc: (u64, u32)) {
        let cap = self.retention.max_entries();
        if cap == 0 || self.store.live_len() <= cap {
            return;
        }
        while self.store.live_len() > cap {
            let Some((_evicted_ver, evicted_key)) = self.retention.pop_oldest_fifo() else {
                break;
            };
            let tombstone = (self.consistency == Consistency::Regional).then_some(DictEntry {
                value: None,
                version,
                hlc_ms: hlc.0,
                logical: hlc.1,
                region_id: self.region_id,
                expires_at_ms: 0,
            });
            if let Some((_old_ver, old_exp)) =
                self.store.delete_key(evicted_key.as_ref(), tombstone)
            {
                self.retention.remove_expiry(old_exp, evicted_key.as_ref());
                if self.consistency == Consistency::Regional {
                    self.dirty_gen += 1;
                    let write_gen = self.dirty_gen;
                    self.dirty_keys.insert(evicted_key.to_vec(), write_gen);
                }
                if let Some(ref mut cl) = self.change_log {
                    cl.record(version, evicted_key.as_ref(), true);
                }
            }
        }
    }

    fn put_internal(
        &mut self,
        key: Vec<u8>,
        value: StoredValue,
        version: u64,
        hlc: (u64, u32),
        now_ms: u64,
    ) {
        let expires_at_ms = self.retention.compute_expires_at_ms(now_ms);
        let need_key_after = self.consistency == Consistency::Regional
            || self.change_log.is_some()
            || self.retention.max_entries() > 0
            || self.retention.default_ttl_ms() > 0;
        let key_copy = need_key_after.then(|| key.clone());
        let prev_live = self.store.insert_live(
            key,
            DictEntry {
                value: Some(value),
                version,
                hlc_ms: hlc.0,
                logical: hlc.1,
                region_id: self.region_id,
                expires_at_ms,
            },
        );
        if let Some(k) = key_copy {
            self.retention.on_put(&k, prev_live, version, expires_at_ms);
            if let Some(ref mut cl) = self.change_log {
                cl.record(version, &k, false);
            }
            if self.consistency == Consistency::Regional {
                self.dirty_gen += 1;
                let write_gen = self.dirty_gen;
                self.dirty_keys.insert(k, write_gen);
            }
            if self.retention.max_entries() > 0 {
                self.evict_for_capacity(version, hlc);
            }
        }
    }

    fn delete_internal(&mut self, key: &[u8], version: u64, hlc: (u64, u32)) -> bool {
        let tombstone = (self.consistency == Consistency::Regional).then_some(DictEntry {
            value: None,
            version,
            hlc_ms: hlc.0,
            logical: hlc.1,
            region_id: self.region_id,
            expires_at_ms: 0,
        });
        let prev_live = self.store.delete_key(key, tombstone);
        if let Some((old_ver, old_exp)) = prev_live {
            self.retention.on_remove(old_ver, old_exp, key);
            if let Some(ref mut cl) = self.change_log {
                cl.record(version, key, true);
            }
        }
        if self.consistency == Consistency::Regional {
            self.dirty_gen += 1;
            let write_gen = self.dirty_gen;
            self.dirty_keys.insert(key.to_vec(), write_gen);
        }
        prev_live.is_some()
    }
}

/// Thread-safe KV dictionary supporting concurrent reads, serialized writes, CAS, OCC transactions,
/// incremental `DictChanges` watch, bounded capacity / TTL retention, and LWW-Element-Map CRDT
/// delta sync.
pub struct DictObject {
    inner: RwLock<DictInner>,
    /// Pure leaf lock coordinating `DictChanges` long-poll waiters (lock order: `inner -> wait_mu`).
    wait_mu: Mutex<DictWaitState>,
    wait_cv: Condvar,
    wait_seq: AtomicU64,
    /// Serializes out-of-lock scan index builds so concurrent cold scans never duplicate work.
    scan_build_lock: Mutex<()>,
    has_scan_index: AtomicBool,
    last_scan_ms: AtomicU64,
    scan_builds: AtomicU64,
    scan_drops: AtomicU64,
    indexed_scans: AtomicU64,
    last_scan_keys_examined: AtomicU64,
    has_change_log: AtomicBool,
    last_watch_ms: AtomicU64,
    has_expiring_entries: AtomicBool,
}

impl std::fmt::Debug for DictObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("DictObject")
            .field("consistency", &g.consistency)
            .field("region_id", &g.region_id)
            .field("epoch", &g.epoch)
            .field("version", &g.version)
            .field("live_len", &g.store.live_len())
            .finish()
    }
}

impl DictObject {
    pub fn new(consistency: Consistency, region_id: u32) -> Self {
        Self::new_with_retention(consistency, region_id, 1, 0, 0)
    }

    pub fn new_with_retention(
        consistency: Consistency,
        region_id: u32,
        epoch: u64,
        max_entries: u64,
        default_ttl_ms: u64,
    ) -> Self {
        Self {
            inner: RwLock::new(DictInner {
                consistency,
                region_id,
                epoch: epoch | 1,
                version: 0,
                last_hlc_ms: 0,
                last_logical: 0,
                dirty_gen: 0,
                store: DictStore::new(),
                dirty_keys: HashMap::with_hasher(FastBuildHasher::new()),
                debit_dedup: None,
                retention: DictRetention::new(max_entries, default_ttl_ms),
                change_log: None,
            }),
            wait_mu: Mutex::new(DictWaitState::default()),
            wait_cv: Condvar::new(),
            wait_seq: AtomicU64::new(0),
            scan_build_lock: Mutex::new(()),
            has_scan_index: AtomicBool::new(false),
            last_scan_ms: AtomicU64::new(0),
            scan_builds: AtomicU64::new(0),
            scan_drops: AtomicU64::new(0),
            indexed_scans: AtomicU64::new(0),
            last_scan_keys_examined: AtomicU64::new(0),
            has_change_log: AtomicBool::new(false),
            last_watch_ms: AtomicU64::new(0),
            has_expiring_entries: AtomicBool::new(false),
        }
    }

    /// Replicated non-zero epoch identifying this dictionary instance.
    pub fn epoch(&self) -> u64 {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).epoch
    }

    /// Notify parked `DictChanges` waiters after a state change. Must be called while holding
    /// `self.inner.write()` when `g.change_log.is_some()` so waiters never miss a wakeup.
    #[inline]
    pub(super) fn notify_change(&self) {
        let mut w = self.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
        w.seq = w.seq.wrapping_add(1);
        self.wait_seq.store(w.seq, Ordering::Release);
        if w.waiters > 0 {
            self.wait_cv.notify_all();
        }
    }

    /// Sync atomic expiring-entries flag and notify change-log waiters while still holding
    /// `self.inner.write()`.
    #[inline]
    fn finish_mutation(&self, g: &DictInner) {
        self.has_expiring_entries
            .store(g.retention.has_expiring_entries(), Ordering::Release);
        if g.change_log.is_some() {
            self.notify_change();
        }
    }

    /// Mark the dictionary closed (delete / shutdown / resync) and wake all `DictChanges` waiters.
    pub fn close_and_wake(&self) {
        let mut w = self.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
        w.closed = true;
        w.seq = w.seq.wrapping_add(1);
        self.wait_seq.store(w.seq, Ordering::Release);
        self.wait_cv.notify_all();
    }

    /// Wake all parked `DictChanges` waiters (e.g., on `CancelStream`).
    pub fn wake_waiters(&self) {
        let w = self.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
        if w.waiters > 0 {
            self.wait_cv.notify_all();
        }
    }

    /// Lock-free check for whether this dictionary currently tracks any expiring entries.
    #[inline]
    pub fn has_expiring_entries(&self) -> bool {
        self.has_expiring_entries.load(Ordering::Acquire)
    }

    /// Locked check for whether this dictionary currently tracks any expiring entries.
    pub fn has_expiring_entries_locked(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .retention
            .has_expiring_entries()
    }

    /// Collect up to `max_keys` expired keys (`expires_at_ms <= now_ms`) without mutating state.
    pub fn expired_keys_batch(&self, now_ms: u64, max_keys: usize) -> Vec<Vec<u8>> {
        if !self.has_expiring_entries.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .retention
            .expired_keys_batch(now_ms, max_keys)
    }

    /// Atomically sweep up to `max_keys` entries whose `expires_at_ms <= now_ms` under the write
    /// lock. Unlike pre-collecting keys under a read lock and proposing an unconditional delete,
    /// any key concurrently refreshed with `expires_at_ms > now_ms` before apply is preserved.
    /// Returns `(swept_count, version)`.
    pub fn sweep_expired_batch(&self, now_ms: u64, max_keys: u32) -> (u32, u64) {
        if !self.has_expiring_entries.load(Ordering::Acquire) || max_keys == 0 {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            return (0, g.version);
        }
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if g.retention.count_expired_at(now_ms) == 0 {
            return (0, g.version);
        }
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        let swept = g.sweep_expired_bounded(now_ms, max_keys as usize, ver, hlc) as u32;
        self.finish_mutation(&g);
        (swept, ver)
    }

    /// Lock-free check for whether a derived `DictScan` ordered key index is currently built.
    #[inline]
    pub fn has_scan_index(&self) -> bool {
        self.has_scan_index.load(Ordering::Acquire)
    }

    /// Locked check for whether the derived `DictScan` key index is installed.
    /// Synchronizes with index installation through `self.inner`.
    pub fn has_scan_index_locked(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .store
            .is_scan_index_ready()
    }

    /// Snapshot derived scan-index statistics for testing and diagnostics.
    #[doc(hidden)]
    pub fn scan_index_stats(&self) -> DictScanIndexStats {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        DictScanIndexStats {
            has_index: g.store.is_scan_index_ready(),
            index_len: g.store.scan_index_len(),
            builds: self.scan_builds.load(Ordering::Relaxed),
            drops: self.scan_drops.load(Ordering::Relaxed),
            indexed_scans: self.indexed_scans.load(Ordering::Relaxed),
            index_mutations: g.store.index_mutations(),
            last_keys_examined: self.last_scan_keys_examined.load(Ordering::Relaxed),
        }
    }

    /// Drop the derived ordered `DictScan` key index if it has been idle for at least `idle_ms`.
    /// Intended for periodic background maintenance (`DataService::tick_reaper`), never from a
    /// read-only path. Deallocates the `BTreeSet` outside the write lock.
    pub fn drop_index_if_idle(&self, now_ms: u64, idle_ms: u64) -> bool {
        if !self.has_scan_index.load(Ordering::Acquire) {
            return false;
        }
        let last = self.last_scan_ms.load(Ordering::Acquire);
        if last > now_ms.saturating_add(idle_ms) {
            // The clock stepped back by more than the idle period: count from now. A tick that
            // read its time just before a scan is behind by far less and must not rewind it.
            self.last_scan_ms.fetch_min(now_ms, Ordering::AcqRel);
            return false;
        }
        if now_ms.saturating_sub(last) < idle_ms {
            return false;
        }
        let dropped = {
            let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let last = self.last_scan_ms.load(Ordering::Acquire);
            if now_ms.saturating_sub(last) < idle_ms {
                return false;
            }
            let old = g.store.drop_scan_index();
            if old.is_some() {
                self.has_scan_index.store(false, Ordering::Release);
                self.scan_drops.fetch_add(1, Ordering::Relaxed);
            }
            old
        };
        let did_drop = dropped.is_some();
        drop(dropped);
        did_drop
    }

    /// Collect all live spilled [`BlobId`]s referenced by this dictionary (GC root enumeration).
    pub fn collect_live_blobs(&self, out: &mut HashSet<BlobId>) {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        for entry in g.store.map().values() {
            if let Some(ref val) = entry.value
                && let Some(id) = val.blob_id()
            {
                out.insert(id);
            }
        }
    }

    pub fn len(&self) -> u64 {
        self.len_at(None)
    }

    /// Non-mutating live entry count, excluding entries expired at `eval_now_ms` when `Some`.
    pub fn len_at(&self, eval_now_ms: Option<u64>) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .live_len_at(eval_now_ms)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn version(&self) -> u64 {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).version
    }

    /// Clear all live keys (recording tombstones in `Regional` mode so deletes converge).
    pub fn clear(&self, now_ms: u64) -> (u64, u64) {
        self.clear_checked(MutationCheck::default(), now_ms)
            .expect("unrestricted mutation")
    }

    pub(crate) fn clear_checked(
        &self,
        check: MutationCheck<'_>,
        now_ms: u64,
    ) -> Result<(u64, u64), DataError> {
        let (cleared, ver, old_index) = {
            let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
            let cleared = g.store.live_len();
            if cleared == 0 {
                return Ok((0, g.version));
            }
            let ver = g.bump_version();
            let hlc = g.next_hlc(now_ms);
            let old_index = if g.consistency == Consistency::Regional {
                let region_id = g.region_id;
                let DictInner {
                    ref mut store,
                    ref mut dirty_gen,
                    ref mut dirty_keys,
                    ..
                } = *g;
                store.clear_regional(ver, hlc, region_id, dirty_gen, dirty_keys)
            } else {
                g.store.clear_global()
            };
            g.debit_dedup = None;
            g.retention.clear();
            if let Some(ref mut cl) = g.change_log {
                cl.reset_to(ver);
            }
            self.finish_mutation(&g);
            (cleared, ver, old_index)
        };
        drop(old_index);
        Ok((cleared, ver))
    }

    /// Update local cached state for a remote-homed `Global` dict after a forwarded read/write.
    pub fn apply_cache_put(&self, key: Vec<u8>, value: StoredValue, version: u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.version = g.version.max(version);
        let region_id = g.region_id;
        let prev_live = g.store.insert_live(
            key.clone(),
            DictEntry {
                value: Some(value),
                version,
                hlc_ms: 0,
                logical: 0,
                region_id,
                expires_at_ms: 0,
            },
        );
        g.retention.on_put(&key, prev_live, version, 0);
        if let Some(ref mut cl) = g.change_log {
            cl.record(version, &key, false);
        }
        self.finish_mutation(&g);
    }

    /// Remove cached key for a remote-homed `Global` dict.
    pub fn apply_cache_delete(&self, key: &[u8]) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let ver = g.version;
        if let Some((old_ver, old_exp)) = g.store.delete_key(key, None) {
            g.retention.on_remove(old_ver, old_exp, key);
            if let Some(ref mut cl) = g.change_log {
                cl.record(ver, key, true);
            }
            self.finish_mutation(&g);
        }
    }
}
