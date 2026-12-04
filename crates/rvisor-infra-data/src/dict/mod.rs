//! High-throughput `Dict` primitive with per-object `RwLock`, zero-dependency fast keyed hashing,
//! optimistic concurrency transactions (`DictTx`), CAS, and LWW-Element-Map CRDT cross-region merge.

mod crdt;
mod debit;
#[cfg(test)]
mod debit_test;
mod ops;
mod scan;
mod snapshot;
mod store;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

use rvisor_blob::BlobId;

pub use debit::DEFAULT_MAX_DEBIT_DEDUP_ENTRIES;
use debit::DebitDedupLog;
pub use snapshot::FrozenDict;
use store::DictStore;

use crate::catalog::StoredValue;
use crate::error::DataError;
use crate::proto::Consistency;
use crate::service::MutationCheck;
use crate::util::FastBuildHasher;

/// Default idle period before a dictionary drops its derived ordered `DictScan` key index (60 s).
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
}

impl DictEntry {
    #[inline]
    fn lww_key(&self) -> (u64, u32, u32) {
        (self.hlc_ms, self.logical, self.region_id)
    }
}

struct DictInner {
    consistency: Consistency,
    region_id: u32,
    version: u64,
    last_hlc_ms: u64,
    last_logical: u32,
    /// Monotonic generation incremented on every local Regional mutation so concurrent writes
    /// during cross-region `SyncDictDelta` RPCs are never cleared prematurely.
    dirty_gen: u64,
    store: DictStore,
    dirty_keys: HashMap<Vec<u8>, u64, FastBuildHasher>,
    debit_dedup: Option<DebitDedupLog>,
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

    fn put_internal(&mut self, key: Vec<u8>, value: StoredValue, version: u64, hlc: (u64, u32)) {
        let dirty_key = (self.consistency == Consistency::Regional).then(|| key.clone());
        self.store.insert_live(
            key,
            DictEntry {
                value: Some(value),
                version,
                hlc_ms: hlc.0,
                logical: hlc.1,
                region_id: self.region_id,
            },
        );
        if let Some(key) = dirty_key {
            self.dirty_gen += 1;
            let write_gen = self.dirty_gen;
            self.dirty_keys.insert(key, write_gen);
        }
    }

    fn delete_internal(&mut self, key: &[u8], version: u64, hlc: (u64, u32)) -> bool {
        let tombstone = (self.consistency == Consistency::Regional).then_some(DictEntry {
            value: None,
            version,
            hlc_ms: hlc.0,
            logical: hlc.1,
            region_id: self.region_id,
        });
        let was_live = self.store.delete_key(key, tombstone);
        if self.consistency == Consistency::Regional {
            self.dirty_gen += 1;
            let write_gen = self.dirty_gen;
            self.dirty_keys.insert(key.to_vec(), write_gen);
        }
        was_live
    }
}

/// Thread-safe KV dictionary supporting concurrent reads, serialized writes, CAS, OCC transactions,
/// and LWW-Element-Map CRDT delta sync.
pub struct DictObject {
    inner: RwLock<DictInner>,
    /// Serializes out-of-lock scan index builds so concurrent cold scans never duplicate work.
    scan_build_lock: Mutex<()>,
    has_scan_index: AtomicBool,
    last_scan_ms: AtomicU64,
    scan_builds: AtomicU64,
    scan_drops: AtomicU64,
    indexed_scans: AtomicU64,
    last_scan_keys_examined: AtomicU64,
}

impl std::fmt::Debug for DictObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("DictObject")
            .field("consistency", &g.consistency)
            .field("region_id", &g.region_id)
            .field("version", &g.version)
            .field("live_len", &g.store.live_len())
            .finish()
    }
}

impl DictObject {
    pub fn new(consistency: Consistency, region_id: u32) -> Self {
        Self {
            inner: RwLock::new(DictInner {
                consistency,
                region_id,
                version: 0,
                last_hlc_ms: 0,
                last_logical: 0,
                dirty_gen: 0,
                store: DictStore::new(),
                dirty_keys: HashMap::with_hasher(FastBuildHasher::new()),
                debit_dedup: None,
            }),
            scan_build_lock: Mutex::new(()),
            has_scan_index: AtomicBool::new(false),
            last_scan_ms: AtomicU64::new(0),
            scan_builds: AtomicU64::new(0),
            scan_drops: AtomicU64::new(0),
            indexed_scans: AtomicU64::new(0),
            last_scan_keys_examined: AtomicU64::new(0),
        }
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
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .store
            .live_len()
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
        g.store.insert_live(
            key,
            DictEntry {
                value: Some(value),
                version,
                hlc_ms: 0,
                logical: 0,
                region_id,
            },
        );
    }

    /// Remove cached key for a remote-homed `Global` dict.
    pub fn apply_cache_delete(&self, key: &[u8]) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.store.delete_key(key, None);
    }
}
