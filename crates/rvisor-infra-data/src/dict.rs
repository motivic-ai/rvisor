//! High-throughput `Dict` primitive with per-object `RwLock`, zero-dependency fast keyed hashing,
//! optimistic concurrency transactions (`DictTx`), CAS, and LWW-Element-Map CRDT cross-region merge.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

use rvisor_blob::BlobId;

use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{
    BinReader, BinWriter, Consistency, DictCasResp, DictDeltaEntry, DictKeysResp, DictTxWrite,
    MAX_DATA_FRAME_LEN, MAX_DICT_SCAN_LIMIT, MAX_DICT_SCAN_PREVIEW_BYTES,
};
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

/// Encapsulates the hash map, `live_len`, and derived ordered `DictScan` index behind private
/// fields so no mutation path in `DictInner` or `DictObject` can modify the map without keeping
/// `live_len` and `scan_index` in step.
mod store {
    use std::collections::hash_map::Entry;
    use std::collections::{BTreeSet, HashMap};

    use super::{DictEntry, MAX_SCAN_BUILD_OPS};
    use crate::util::FastBuildHasher;

    pub(super) enum ScanIndexState {
        /// No ordered index built. New-key adds and deletes pay a single enum-tag check.
        None,
        /// An out-of-lock build is in progress. Live-set transitions are buffered in `ops`
        /// (`true` = became live, `false` = became dead/removed); `clear()` sets `cleared = true`
        /// and empties `ops`.
        Building {
            cleared: bool,
            overflowed: bool,
            ops: Vec<(Box<[u8]>, bool)>,
        },
        /// Ordered index of strictly live keys (`entry.value.is_some()`).
        Ready(BTreeSet<Box<[u8]>>),
    }

    impl ScanIndexState {
        #[inline]
        fn on_key_added(&mut self, key: &[u8], mutations: &mut u64) {
            match self {
                Self::None => {}
                Self::Ready(set) => {
                    set.insert(Box::<[u8]>::from(key));
                    *mutations += 1;
                }
                Self::Building {
                    overflowed, ops, ..
                } => {
                    *mutations += 1;
                    if !*overflowed {
                        if ops.len() >= MAX_SCAN_BUILD_OPS {
                            ops.clear();
                            *overflowed = true;
                        } else {
                            ops.push((Box::<[u8]>::from(key), true));
                        }
                    }
                }
            }
        }

        #[inline]
        fn on_key_removed(&mut self, key: &[u8], mutations: &mut u64) {
            match self {
                Self::None => {}
                Self::Ready(set) => {
                    set.remove(key);
                    *mutations += 1;
                }
                Self::Building {
                    overflowed, ops, ..
                } => {
                    *mutations += 1;
                    if !*overflowed {
                        if ops.len() >= MAX_SCAN_BUILD_OPS {
                            ops.clear();
                            *overflowed = true;
                        } else {
                            ops.push((Box::<[u8]>::from(key), false));
                        }
                    }
                }
            }
        }

        #[inline]
        fn on_clear(&mut self, mutations: &mut u64) -> Option<BTreeSet<Box<[u8]>>> {
            match self {
                Self::None => None,
                Self::Ready(set) => {
                    *mutations += 1;
                    if set.is_empty() {
                        None
                    } else {
                        Some(std::mem::take(set))
                    }
                }
                Self::Building {
                    cleared,
                    overflowed,
                    ops,
                } => {
                    *mutations += 1;
                    *cleared = true;
                    *overflowed = false;
                    ops.clear();
                    None
                }
            }
        }
    }

    pub(super) struct DictStore {
        map: HashMap<Vec<u8>, DictEntry, FastBuildHasher>,
        live_len: u64,
        scan_index: ScanIndexState,
        index_mutations: u64,
    }

    impl DictStore {
        pub(super) fn new() -> Self {
            Self {
                map: HashMap::with_hasher(FastBuildHasher::new()),
                live_len: 0,
                scan_index: ScanIndexState::None,
                index_mutations: 0,
            }
        }

        #[inline]
        pub(super) fn map(&self) -> &HashMap<Vec<u8>, DictEntry, FastBuildHasher> {
            &self.map
        }

        #[inline]
        pub(super) fn live_len(&self) -> u64 {
            self.live_len
        }

        #[inline]
        pub(super) fn scan_index_ready(&self) -> Option<&BTreeSet<Box<[u8]>>> {
            match &self.scan_index {
                ScanIndexState::Ready(set) => Some(set),
                _ => None,
            }
        }

        #[inline]
        pub(super) fn is_scan_index_ready(&self) -> bool {
            matches!(self.scan_index, ScanIndexState::Ready(_))
        }

        #[inline]
        pub(super) fn scan_index_len(&self) -> usize {
            match &self.scan_index {
                ScanIndexState::Ready(set) => set.len(),
                _ => 0,
            }
        }

        #[inline]
        pub(super) fn index_mutations(&self) -> u64 {
            self.index_mutations
        }

        /// Insert or overwrite a live entry. Overwriting an already-live key never touches the
        /// ordered scan index.
        #[inline]
        pub(super) fn insert_live(&mut self, key: Vec<u8>, entry: DictEntry) {
            debug_assert!(entry.value.is_some());
            match self.map.entry(key) {
                Entry::Occupied(mut occ) => {
                    let existing = occ.get_mut();
                    let was_live = existing.value.is_some();
                    *existing = entry;
                    if !was_live {
                        self.live_len += 1;
                        self.scan_index
                            .on_key_added(occ.key(), &mut self.index_mutations);
                    }
                }
                Entry::Vacant(vac) => {
                    self.live_len += 1;
                    self.scan_index
                        .on_key_added(vac.key(), &mut self.index_mutations);
                    vac.insert(entry);
                }
            }
        }

        /// Insert or overwrite an entry that may be live (`Some`) or a tombstone (`None`), used
        /// by CRDT LWW delta merge.
        #[inline]
        pub(super) fn upsert_entry(&mut self, key: Vec<u8>, entry: DictEntry) {
            let now_live = entry.value.is_some();
            match self.map.entry(key) {
                Entry::Occupied(mut occ) => {
                    let existing = occ.get_mut();
                    let was_live = existing.value.is_some();
                    *existing = entry;
                    match (was_live, now_live) {
                        (false, true) => {
                            self.live_len += 1;
                            self.scan_index
                                .on_key_added(occ.key(), &mut self.index_mutations);
                        }
                        (true, false) => {
                            self.live_len -= 1;
                            self.scan_index
                                .on_key_removed(occ.key(), &mut self.index_mutations);
                        }
                        _ => {}
                    }
                }
                Entry::Vacant(vac) => {
                    if now_live {
                        self.live_len += 1;
                        self.scan_index
                            .on_key_added(vac.key(), &mut self.index_mutations);
                    }
                    vac.insert(entry);
                }
            }
        }

        /// Delete a key: in `Regional` mode records `tombstone` (`Some`), otherwise removes the
        /// entry (`None`). Returns whether the key was live before the delete.
        #[inline]
        pub(super) fn delete_key(&mut self, key: &[u8], tombstone: Option<DictEntry>) -> bool {
            match tombstone {
                Some(tomb) => {
                    debug_assert!(tomb.value.is_none());
                    if let Some(existing) = self.map.get_mut(key) {
                        let was_live = existing.value.is_some();
                        *existing = tomb;
                        if was_live {
                            self.live_len -= 1;
                            self.scan_index
                                .on_key_removed(key, &mut self.index_mutations);
                        }
                        was_live
                    } else {
                        self.map.insert(key.to_vec(), tomb);
                        false
                    }
                }
                None => {
                    if let Some(old) = self.map.remove(key)
                        && old.value.is_some()
                    {
                        self.live_len -= 1;
                        self.scan_index
                            .on_key_removed(key, &mut self.index_mutations);
                        true
                    } else {
                        false
                    }
                }
            }
        }

        /// Clear all entries in `Global` mode. Returns any previous index set so the caller can
        /// drop it outside the write lock.
        pub(super) fn clear_global(&mut self) -> Option<BTreeSet<Box<[u8]>>> {
            self.map.clear();
            self.live_len = 0;
            self.scan_index.on_clear(&mut self.index_mutations)
        }

        /// Tombstone all live entries in `Regional` mode and record them as dirty for sync.
        /// Returns any previous index set so the caller can drop it outside the write lock.
        pub(super) fn clear_regional(
            &mut self,
            ver: u64,
            hlc: (u64, u32),
            region_id: u32,
            dirty_gen: &mut u64,
            dirty_keys: &mut HashMap<Vec<u8>, u64, FastBuildHasher>,
        ) -> Option<BTreeSet<Box<[u8]>>> {
            for (k, entry) in &mut self.map {
                if entry.value.is_some() {
                    entry.value = None;
                    entry.version = ver;
                    entry.hlc_ms = hlc.0;
                    entry.logical = hlc.1;
                    entry.region_id = region_id;
                    *dirty_gen += 1;
                    dirty_keys.insert(k.clone(), *dirty_gen);
                }
            }
            self.live_len = 0;
            self.scan_index.on_clear(&mut self.index_mutations)
        }

        /// Wholesale replacement of entries (snapshot restore). Drops any existing or in-progress
        /// scan index and returns the old state so the caller can drop it outside the write lock.
        pub(super) fn replace_all(
            &mut self,
            map: HashMap<Vec<u8>, DictEntry, FastBuildHasher>,
            live_len: u64,
        ) -> ScanIndexState {
            self.map = map;
            self.live_len = live_len;
            std::mem::replace(&mut self.scan_index, ScanIndexState::None)
        }

        pub(super) fn begin_scan_index_build(&mut self) {
            if matches!(self.scan_index, ScanIndexState::None) {
                self.scan_index = ScanIndexState::Building {
                    cleared: false,
                    overflowed: false,
                    ops: Vec::new(),
                };
            }
        }

        pub(super) fn abort_scan_index_build(&mut self) {
            if matches!(self.scan_index, ScanIndexState::Building { .. }) {
                self.scan_index = ScanIndexState::None;
            }
        }

        /// Replay key-set transitions recorded during the out-of-lock build onto `set` and
        /// install the result as `Ready`. Returns `false` if a `restore_snapshot` or delta-log
        /// overflow raced with the build. Any replaced set remains in `set` for the caller to
        /// drop outside the write lock.
        pub(super) fn finish_scan_index_build(&mut self, set: &mut BTreeSet<Box<[u8]>>) -> bool {
            match std::mem::replace(&mut self.scan_index, ScanIndexState::None) {
                ScanIndexState::Building {
                    cleared,
                    overflowed: false,
                    ops,
                } => {
                    let mut target = if cleared {
                        BTreeSet::new()
                    } else {
                        std::mem::take(set)
                    };
                    for (k, is_live) in ops {
                        if is_live {
                            target.insert(k);
                        } else {
                            target.remove(k.as_ref());
                        }
                    }
                    self.scan_index = ScanIndexState::Ready(target);
                    true
                }
                ScanIndexState::Ready(existing) => {
                    self.scan_index = ScanIndexState::Ready(existing);
                    true
                }
                ScanIndexState::Building {
                    overflowed: true, ..
                }
                | ScanIndexState::None => false,
            }
        }

        pub(super) fn install_scan_index(&mut self, set: BTreeSet<Box<[u8]>>) {
            self.scan_index = ScanIndexState::Ready(set);
        }

        pub(super) fn drop_scan_index(&mut self) -> Option<BTreeSet<Box<[u8]>>> {
            match self.scan_index {
                ScanIndexState::Ready(_) => {
                    let ScanIndexState::Ready(set) =
                        std::mem::replace(&mut self.scan_index, ScanIndexState::None)
                    else {
                        unreachable!();
                    };
                    Some(set)
                }
                ScanIndexState::None | ScanIndexState::Building { .. } => None,
            }
        }
    }
}

use store::DictStore;

/// Live key bytes copied into one flat buffer, with each key's end offset.
fn live_key_arena(store: &DictStore) -> (Vec<u8>, Vec<usize>) {
    let live = store.live_len() as usize;
    let mut arena = Vec::with_capacity(live.saturating_mul(24));
    let mut ends = Vec::with_capacity(live);
    for (k, entry) in store.map() {
        if entry.value.is_some() {
            arena.extend_from_slice(k);
            ends.push(arena.len());
        }
    }
    (arena, ends)
}

fn build_btree_from_arena(arena: &[u8], ends: &[usize]) -> BTreeSet<Box<[u8]>> {
    let mut slices: Vec<&[u8]> = Vec::with_capacity(ends.len());
    let mut prev = 0usize;
    for &end in ends {
        slices.push(&arena[prev..end]);
        prev = end;
    }
    slices.sort_unstable();
    slices.into_iter().map(Box::<[u8]>::from).collect()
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

    /// Batched `DictGet` encoding directly into `out`.
    /// Enforces `MAX_DATA_FRAME_LEN` BEFORE allocating snapshots or writing wire bytes so
    /// repeated-key amplification requests cannot OOM the server.
    pub fn get_batch_into_writer(
        &self,
        keys: &[&[u8]],
        spiller: &BlobSpiller,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let max_frame = MAX_DATA_FRAME_LEN as usize;
        let deferred: Option<Vec<Option<(u64, StoredValue)>>>;
        {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let entries = g.store.map();
            let mut any_spilled = false;
            let mut wire_bytes = 4usize; // count: u32
            for &k in keys {
                let entry_wire = if let Some(entry) = entries.get(k)
                    && let Some(ref val) = entry.value
                {
                    if val.is_spilled() {
                        any_spilled = true;
                    }
                    13usize.saturating_add(val.byte_len()) // present(1) + ver(8) + len(4) + bytes
                } else {
                    1usize // present(1)
                };
                wire_bytes = wire_bytes.saturating_add(entry_wire);
                if wire_bytes > max_frame {
                    return Err(DataError::InvalidFrame(format!(
                        "DictGet response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                    )));
                }
            }
            if !any_spilled {
                out.reserve(wire_bytes);
                out.write_u32(keys.len() as u32);
                for &k in keys {
                    if let Some(entry) = entries.get(k)
                        && let Some(ref val) = entry.value
                    {
                        out.write_u8(1);
                        out.write_u64(entry.version);
                        if let Some(slice) = val.as_inline_slice() {
                            out.write_bytes(slice);
                        }
                    } else {
                        out.write_u8(0);
                    }
                }
                return Ok(());
            }

            let mut snap = Vec::with_capacity(keys.len());
            for &k in keys {
                if let Some(entry) = entries.get(k)
                    && let Some(ref val) = entry.value
                {
                    snap.push(Some((entry.version, val.clone())));
                } else {
                    snap.push(None);
                }
            }
            deferred = Some(snap);
        }

        if let Some(snap) = deferred {
            let start_len = out.len();
            out.write_u32(snap.len() as u32);
            for item in snap {
                match item {
                    Some((ver, val)) => {
                        let next_wire = (out.len() - start_len)
                            .saturating_add(13)
                            .saturating_add(val.byte_len());
                        if next_wire > max_frame {
                            return Err(DataError::InvalidFrame(format!(
                                "DictGet response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                            )));
                        }
                        out.write_u8(1);
                        out.write_u64(ver);
                        spiller.write_resolved_bytes(&val, out)?;
                        if out.len() - start_len > max_frame {
                            return Err(DataError::InvalidFrame(format!(
                                "DictGet response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                            )));
                        }
                    }
                    None => out.write_u8(0),
                }
            }
        }
        Ok(())
    }

    /// Batched `DictPut`. Returns `(new_version, written_count)`.
    pub fn put_batch(&self, pairs: Vec<(Vec<u8>, StoredValue)>, now_ms: u64) -> (u64, u32) {
        self.put_batch_checked(MutationCheck::default(), pairs, now_ms)
            .expect("unrestricted mutation")
    }

    pub(crate) fn put_batch_checked(
        &self,
        check: MutationCheck<'_>,
        pairs: Vec<(Vec<u8>, StoredValue)>,
        now_ms: u64,
    ) -> Result<(u64, u32), DataError> {
        #[cfg(test)]
        let _unwind = crate::service::parked_export::AfterDictUnlock;
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        if pairs.is_empty() {
            return Ok((g.version, 0));
        }
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        let written = pairs.len() as u32;
        for (k, v) in pairs {
            g.put_internal(k, v, ver, hlc);
            #[cfg(test)]
            if crate::service::parked_export::PANIC_AFTER_KEY.replace(false) {
                panic!("injected fault after first dict key");
            }
        }
        Ok((ver, written))
    }

    /// Batched `DictDelete`. Returns `(deleted_count, version)`.
    pub fn delete_batch(&self, keys: &[Vec<u8>], now_ms: u64) -> (u32, u64) {
        self.delete_batch_checked(MutationCheck::default(), keys, now_ms)
            .expect("unrestricted mutation")
    }

    pub(crate) fn delete_batch_checked(
        &self,
        check: MutationCheck<'_>,
        keys: &[Vec<u8>],
        now_ms: u64,
    ) -> Result<(u32, u64), DataError> {
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        if keys.is_empty() {
            return Ok((0, g.version));
        }
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        let mut deleted = 0u32;
        for k in keys {
            if g.delete_internal(k, ver, hlc) {
                deleted += 1;
            }
        }
        Ok((deleted, ver))
    }

    /// Validate a `DictCas` precondition WITHOUT mutating the dictionary (caller holds
    /// `durable_gate` so no concurrent durable writer can race before WAL commit).
    pub fn preview_cas(
        &self,
        key: &[u8],
        expected: Option<&[u8]>,
        spiller: &BlobSpiller,
    ) -> Result<DictCasPreview, DataError> {
        let snap = {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            g.store
                .map()
                .get(key)
                .and_then(|e| e.value.as_ref().map(|v| (e.version, v.clone())))
        };
        let (cur_bytes, cur_ver) = match snap {
            Some((ver, val)) => (Some(spiller.resolve_to_vec(&val)?), ver),
            None => (None, 0),
        };
        let matches = match (cur_bytes.as_deref(), expected) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        if matches {
            Ok(DictCasPreview::Match)
        } else {
            Ok(DictCasPreview::Mismatch {
                version: cur_ver,
                current: cur_bytes,
            })
        }
    }

    /// Apply a previously validated & WAL-committed `DictCas` mutation.
    pub fn apply_cas_swap(
        &self,
        key: Vec<u8>,
        stored_new: Option<StoredValue>,
        now_ms: u64,
    ) -> u64 {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        match stored_new {
            Some(v) => g.put_internal(key, v, ver, hlc),
            None => {
                g.delete_internal(&key, ver, hlc);
            }
        }
        ver
    }

    /// Atomic compare-and-swap on a single key (non-durable direct path).
    pub fn cas(
        &self,
        key: Vec<u8>,
        expected: Option<&[u8]>,
        new_value: Option<Vec<u8>>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictCasResp, DataError> {
        let stored_new = match new_value {
            Some(ref bytes) => Some(spiller.store_slice(bytes)?),
            None => None,
        };
        self.cas_with_stored(key, expected, stored_new, new_value, now_ms, spiller)
    }

    /// Atomic compare-and-swap using an already-spilled candidate [`StoredValue`].
    pub fn cas_with_stored(
        &self,
        key: Vec<u8>,
        expected: Option<&[u8]>,
        stored_new: Option<StoredValue>,
        new_value: Option<Vec<u8>>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictCasResp, DataError> {
        self.cas_with_stored_checked(
            MutationCheck::default(),
            key,
            expected,
            stored_new,
            new_value,
            now_ms,
            spiller,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cas_with_stored_checked(
        &self,
        check: MutationCheck<'_>,
        key: Vec<u8>,
        expected: Option<&[u8]>,
        stored_new: Option<StoredValue>,
        new_value: Option<Vec<u8>>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictCasResp, DataError> {
        let (mut g, cur_bytes, cur_ver) = check.locked(|| {
            let g = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let (cur_bytes, cur_ver) = match g.store.map().get(&key) {
                Some(entry) if entry.value.is_some() => {
                    let bytes = spiller.resolve_to_vec(entry.value.as_ref().unwrap())?;
                    (Some(bytes), entry.version)
                }
                _ => (None, 0),
            };
            Ok::<_, DataError>((g, cur_bytes, cur_ver))
        })??;

        let matches = match (cur_bytes.as_deref(), expected) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b,
            _ => false,
        };

        if !matches {
            return Ok(DictCasResp {
                swapped: false,
                version: cur_ver,
                current: cur_bytes,
            });
        }

        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        match stored_new {
            Some(v) => g.put_internal(key, v, ver, hlc),
            None => {
                g.delete_internal(&key, ver, hlc);
            }
        }
        Ok(DictCasResp {
            swapped: true,
            version: ver,
            current: new_value,
        })
    }

    /// Validate OCC `DictTx` read checks WITHOUT mutating the dictionary.
    pub fn validate_tx(&self, read_checks: &[(Vec<u8>, u64)]) -> Result<(), DataError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let entries = g.store.map();
        for (key, expected_ver) in read_checks {
            let actual_ver = entries
                .get(key)
                .filter(|e| e.value.is_some())
                .map_or(0, |e| e.version);
            if actual_ver != *expected_ver {
                return Err(DataError::TxConflict(format!(
                    "version conflict on key len {}: expected {expected_ver}, actual {actual_ver}",
                    key.len()
                )));
            }
        }
        Ok(())
    }

    /// Apply a pre-spilled list of `DictTx` writes atomically under a single write lock and a
    /// single version bump (used by both durable commit and deterministic WAL replay).
    pub fn apply_prepared_tx(&self, writes: Vec<PreparedDictTxWrite>, now_ms: u64) -> u64 {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        for w in writes {
            match w {
                PreparedDictTxWrite::Put(k, v) => g.put_internal(k, v, ver, hlc),
                PreparedDictTxWrite::Delete(k) => {
                    g.delete_internal(&k, ver, hlc);
                }
            }
        }
        ver
    }

    /// Execute an atomic multi-key optimistic concurrency transaction (`DictTx`) using already
    /// pre-spilled writes (non-durable direct path).
    pub fn tx_prepared(
        &self,
        read_checks: &[(Vec<u8>, u64)],
        prepared: Vec<PreparedDictTxWrite>,
        now_ms: u64,
    ) -> Result<u64, DataError> {
        self.tx_prepared_checked(MutationCheck::default(), read_checks, prepared, now_ms)
    }

    pub(crate) fn tx_prepared_checked(
        &self,
        check: MutationCheck<'_>,
        read_checks: &[(Vec<u8>, u64)],
        prepared: Vec<PreparedDictTxWrite>,
        now_ms: u64,
    ) -> Result<u64, DataError> {
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        for (key, expected_ver) in read_checks {
            let actual_ver = g
                .store
                .map()
                .get(key)
                .filter(|e| e.value.is_some())
                .map_or(0, |e| e.version);
            if actual_ver != *expected_ver {
                return Err(DataError::TxConflict(format!(
                    "version conflict on key len {}: expected {expected_ver}, actual {actual_ver}",
                    key.len()
                )));
            }
        }

        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        for w in prepared {
            match w {
                PreparedDictTxWrite::Put(k, v) => g.put_internal(k, v, ver, hlc),
                PreparedDictTxWrite::Delete(k) => {
                    g.delete_internal(&k, ver, hlc);
                }
            }
        }
        Ok(ver)
    }

    /// Execute an atomic multi-key optimistic concurrency transaction (`DictTx`).
    ///
    /// Each `(key, expected_version)` requires the key to be absent when `expected_version == 0`,
    /// or present with exact `version == expected_version` otherwise. Any mismatch aborts the
    /// entire transaction with [`DataError::TxConflict`].
    pub fn tx(
        &self,
        read_checks: &[(Vec<u8>, u64)],
        writes: Vec<DictTxWrite>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<u64, DataError> {
        let mut prepared = Vec::with_capacity(writes.len());
        for w in writes {
            match w {
                DictTxWrite::Put { key, value } => {
                    prepared.push(PreparedDictTxWrite::Put(key, spiller.store_owned(value)?));
                }
                DictTxWrite::Delete { key } => {
                    prepared.push(PreparedDictTxWrite::Delete(key));
                }
            }
        }
        self.tx_prepared(read_checks, prepared, now_ms)
    }

    /// Paginated prefix scan over live keys sorted lexicographically, strictly bounded to
    /// `MAX_DATA_FRAME_LEN` wire bytes (truncating the page with `done = false` & `next_cursor`).
    pub fn keys(&self, prefix: &[u8], cursor: u64, limit: u32) -> DictKeysResp {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut matching: Vec<&[u8]> = g
            .store
            .map()
            .iter()
            .filter(|(k, e)| e.value.is_some() && k.starts_with(prefix))
            .map(|(k, _)| k.as_slice())
            .collect();
        matching.sort_unstable();
        let total_len = matching.len() as u64;
        let start = usize::try_from(cursor)
            .unwrap_or(usize::MAX)
            .min(matching.len());
        let lim = if limit == 0 { 1024 } else { limit as usize };
        let max_end = start.saturating_add(lim).min(matching.len());

        // DictKeys response header: next_cursor(8) + done(1) + total_len(8) + count(4) = 21 bytes.
        let frame_budget = MAX_DATA_FRAME_LEN as usize;
        let mut wire_bytes = 21usize;
        let mut keys = Vec::new();
        for &k in &matching[start..max_end] {
            let key_wire = 4usize.saturating_add(k.len());
            if wire_bytes.saturating_add(key_wire) > frame_budget {
                break;
            }
            wire_bytes += key_wire;
            keys.push(k.to_vec());
        }
        let actual_end = start + keys.len();
        let next_cursor = actual_end as u64;
        let done = actual_end >= matching.len();
        DictKeysResp {
            next_cursor,
            done,
            total_len,
            keys,
        }
    }

    /// Build the derived live-key ordered index with sorting and `BTreeSet` construction running
    /// outside the dictionary lock. Concurrent key-set mutations during the build are buffered in
    /// `ScanIndexState::Building` and applied before installation.
    fn ensure_scan_index(&self, now_ms: u64) {
        let _build_guard = self
            .scan_build_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            if g.store.is_scan_index_ready() {
                self.last_scan_ms.fetch_max(now_ms, Ordering::AcqRel);
                return;
            }
        }

        // Reset `Building -> None` if an allocation panic unwinds mid-build so writers never keep
        // buffering delta ops.
        struct BuildResetGuard<'a> {
            inner: &'a RwLock<DictInner>,
            active: bool,
        }
        impl Drop for BuildResetGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
                    g.store.abort_scan_index_build();
                }
            }
        }

        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .store
            .begin_scan_index_build();
        let mut reset_guard = BuildResetGuard {
            inner: &self.inner,
            active: true,
        };

        // One pass under the read lock; the sort and the set are built with no lock held.
        let (arena, ends) = {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            live_key_arena(&g.store)
        };
        let set = build_btree_from_arena(&arena, &ends);
        drop((arena, ends));

        self.install_scan_index_build(set, now_ms);
        reset_guard.active = false;
    }

    /// Install a set built outside the lock, replaying the writes logged meanwhile. If a snapshot
    /// restore or a delta-log overflow raced the build, the index is built under the write lock.
    fn install_scan_index_build(&self, mut set: BTreeSet<Box<[u8]>>, now_ms: u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if !g.store.finish_scan_index_build(&mut set) {
            let (arena, ends) = live_key_arena(&g.store);
            g.store
                .install_scan_index(build_btree_from_arena(&arena, &ends));
        }
        self.last_scan_ms.fetch_max(now_ms, Ordering::AcqRel);
        self.has_scan_index.store(true, Ordering::Release);
        self.scan_builds.fetch_add(1, Ordering::Relaxed);
        drop(g);
        drop(set);
    }

    /// Key-cursor paginated scan over live entries matching `prefix` strictly above `after_key`,
    /// ascending in byte order. Builds a derived live-key ordered index on the first scan and
    /// serves each page as a bounded range read under the read lock; any spilled preview range
    /// reads execute after releasing the read lock.
    #[allow(clippy::too_many_arguments)]
    pub fn scan_into_writer(
        &self,
        prefix: &[u8],
        after_key: Option<&[u8]>,
        limit: u32,
        preview_bytes: u32,
        now_ms: u64,
        spiller: &BlobSpiller,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let lim = if limit == 0 {
            MAX_DICT_SCAN_LIMIT
        } else {
            limit.min(MAX_DICT_SCAN_LIMIT)
        } as usize;
        let preview_cap = preview_bytes.min(MAX_DICT_SCAN_PREVIEW_BYTES) as usize;
        let max_frame = MAX_DATA_FRAME_LEN as usize;

        struct DeferredScanPage {
            done: bool,
            dict_version: u64,
            live_len: u64,
            entries: Vec<(Vec<u8>, u64, StoredValue)>,
        }

        let lower = match after_key {
            Some(after) if after >= prefix => Bound::Excluded(after),
            _ if !prefix.is_empty() => Bound::Included(prefix),
            _ => Bound::Unbounded,
        };

        let deferred: Option<DeferredScanPage>;
        loop {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let Some(index) = g.store.scan_index_ready() else {
                drop(g);
                self.ensure_scan_index(now_ms);
                continue;
            };

            self.last_scan_ms.fetch_max(now_ms, Ordering::AcqRel);
            debug_assert_eq!(
                index.len(),
                g.store.live_len() as usize,
                "scan index length drifted from live_len"
            );

            let dict_version = g.version;
            let live_len = g.store.live_len();
            let entries = g.store.map();

            // Response header: done(1) + dict_version(8) + live_len(8) + count(4) = 21 bytes.
            let mut wire_bytes = 21usize;
            let mut selected: Vec<(&[u8], &DictEntry)> = Vec::with_capacity(lim);
            let mut has_more = false;
            let mut any_spilled_preview = false;
            let mut examined = 0u64;

            for k in index.range::<[u8], _>((lower, Bound::Unbounded)) {
                let k_slice: &[u8] = k.as_ref();
                if !k_slice.starts_with(prefix) {
                    break;
                }
                examined += 1;

                let Some(entry) = entries.get(k_slice) else {
                    debug_assert!(false, "scan index contains key absent from map");
                    continue;
                };
                let Some(val) = entry.value.as_ref() else {
                    debug_assert!(false, "scan index contains tombstoned key");
                    continue;
                };

                if selected.len() == lim {
                    has_more = true;
                    break;
                }

                let preview_len = preview_cap.min(val.byte_len());
                // Entry: key_len(4) + key + version(8) + value_len(8) + preview_len(4) + preview.
                let entry_wire = 24usize
                    .saturating_add(k_slice.len())
                    .saturating_add(preview_len);
                if wire_bytes.saturating_add(entry_wire) > max_frame {
                    if selected.is_empty() {
                        return Err(DataError::InvalidFrame(format!(
                            "DictScan entry exceeds max frame size {MAX_DATA_FRAME_LEN}"
                        )));
                    }
                    has_more = true;
                    break;
                }
                wire_bytes += entry_wire;
                if preview_len > 0 && val.is_spilled() {
                    any_spilled_preview = true;
                }
                selected.push((k_slice, entry));
            }

            self.indexed_scans.fetch_add(1, Ordering::Relaxed);
            self.last_scan_keys_examined
                .store(examined, Ordering::Relaxed);

            let done = !has_more;
            if !any_spilled_preview {
                out.reserve(wire_bytes);
                out.write_u8(u8::from(done));
                out.write_u64(dict_version);
                out.write_u64(live_len);
                out.write_u32(selected.len() as u32);
                for (k_slice, entry) in &selected {
                    let val = entry.value.as_ref().expect("scan filtered to live entries");
                    out.write_bytes(k_slice);
                    out.write_u64(entry.version);
                    out.write_u64(val.byte_len() as u64);
                    let take = preview_cap.min(val.byte_len());
                    if take == 0 {
                        out.write_bytes(&[]);
                    } else if let Some(slice) = val.as_inline_slice() {
                        out.write_bytes(&slice[..take]);
                    }
                }
                return Ok(());
            }

            let mut snap = Vec::with_capacity(selected.len());
            for (k_slice, entry) in &selected {
                let val = entry.value.as_ref().expect("scan filtered to live entries");
                snap.push((k_slice.to_vec(), entry.version, val.clone()));
            }
            deferred = Some(DeferredScanPage {
                done,
                dict_version,
                live_len,
                entries: snap,
            });
            break;
        }

        if let Some(page) = deferred {
            out.write_u8(u8::from(page.done));
            out.write_u64(page.dict_version);
            out.write_u64(page.live_len);
            out.write_u32(page.entries.len() as u32);
            for (key, version, val) in page.entries {
                out.write_bytes(&key);
                out.write_u64(version);
                out.write_u64(val.byte_len() as u64);
                spiller.write_preview_bytes(&val, preview_cap, out)?;
            }
        }
        Ok(())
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

    pub fn has_dirty_deltas(&self) -> bool {
        !self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .dirty_keys
            .is_empty()
    }

    /// Snapshot `(dirty_gen, dirty_deltas)` BEFORE cross-region RPCs so concurrent writes made
    /// during the RPC retain `gen > snap_gen` when [`Self::clear_dirty_up_to`] is called.
    pub fn export_dirty_deltas_with_gen(
        &self,
        spiller: &BlobSpiller,
    ) -> Result<(u64, Vec<DictDeltaEntry>), DataError> {
        let (snap_gen, snapshot): (u64, Vec<(Vec<u8>, DictEntry)>) = {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let snap_gen = g.dirty_gen;
            let entries = g.store.map();
            let snap = g
                .dirty_keys
                .keys()
                .filter_map(|k| entries.get(k).cloned().map(|e| (k.clone(), e)))
                .collect();
            (snap_gen, snap)
        };

        let mut out = Vec::with_capacity(snapshot.len());
        for (key, entry) in snapshot {
            let (deleted, value) = match entry.value {
                Some(ref val) => (false, spiller.resolve_to_vec(val)?),
                None => (true, Vec::new()),
            };
            out.push(DictDeltaEntry {
                key,
                deleted,
                hlc_ms: entry.hlc_ms,
                logical: entry.logical,
                region_id: entry.region_id,
                value,
            });
        }
        Ok((snap_gen, out))
    }

    /// Clear dirty markers ONLY for keys whose write generation `<= snap_gen` (without re-reading
    /// any spilled blobs from disk).
    pub fn clear_dirty_up_to(&self, snap_gen: u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.dirty_keys
            .retain(|_, &mut write_gen| write_gen > snap_gen);
    }

    /// Export dirty (or all) CRDT LWW entries for cross-region `SyncDictDelta`.
    pub fn export_deltas(
        &self,
        all: bool,
        clear_dirty: bool,
        spiller: &BlobSpiller,
    ) -> Result<Vec<DictDeltaEntry>, DataError> {
        let snapshot: Vec<(Vec<u8>, DictEntry)> = {
            let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<Vec<u8>> = if all {
                g.store.map().keys().cloned().collect()
            } else {
                g.dirty_keys.keys().cloned().collect()
            };
            if clear_dirty {
                g.dirty_keys.clear();
            }
            let entries = g.store.map();
            keys.into_iter()
                .filter_map(|k| entries.get(&k).cloned().map(|e| (k, e)))
                .collect()
        };

        let mut out = Vec::with_capacity(snapshot.len());
        for (key, entry) in snapshot {
            let (deleted, value) = match entry.value {
                Some(ref val) => (false, spiller.resolve_to_vec(val)?),
                None => (true, Vec::new()),
            };
            out.push(DictDeltaEntry {
                key,
                deleted,
                hlc_ms: entry.hlc_ms,
                logical: entry.logical,
                region_id: entry.region_id,
                value,
            });
        }
        Ok(out)
    }

    /// Check whether any incoming delta would win LWW merge (read-only check for WAL ordering).
    pub fn would_merge_any(&self, deltas: &[DictDeltaEntry]) -> bool {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let entries = g.store.map();
        deltas.iter().any(|d| {
            let incoming_ts = (d.hlc_ms, d.logical, d.region_id);
            match entries.get(&d.key) {
                None => true,
                Some(existing) => incoming_ts > existing.lww_key(),
            }
        })
    }

    /// Merge remote LWW-Element-Map deltas. Strictly commutative, associative, and idempotent:
    /// a remote entry wins iff `(remote.hlc_ms, remote.logical, remote.region_id) > local`.
    pub fn merge_delta(
        &self,
        deltas: Vec<DictDeltaEntry>,
        spiller: &BlobSpiller,
    ) -> Result<u32, DataError> {
        let mut prepared = Vec::with_capacity(deltas.len());
        for d in deltas {
            let val = if d.deleted {
                None
            } else {
                Some(spiller.store_owned(d.value)?)
            };
            prepared.push((d.key, val, d.hlc_ms, d.logical, d.region_id));
        }

        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let mut merged = 0u32;
        for (key, value, hlc_ms, logical, region_id) in prepared {
            if hlc_ms > g.last_hlc_ms {
                g.last_hlc_ms = hlc_ms;
                g.last_logical = logical;
            } else if hlc_ms == g.last_hlc_ms && logical > g.last_logical {
                g.last_logical = logical;
            }
            let incoming_ts = (hlc_ms, logical, region_id);
            let should_apply = match g.store.map().get(&key) {
                None => true,
                Some(existing) => incoming_ts > existing.lww_key(),
            };
            if should_apply {
                let ver = g.bump_version();
                g.store.upsert_entry(
                    key,
                    DictEntry {
                        value,
                        version: ver,
                        hlc_ms,
                        logical,
                        region_id,
                    },
                );
                merged += 1;
            }
        }
        Ok(merged)
    }

    /// Estimate the serialized byte size produced by [`Self::encode_snapshot`].
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut total = 24usize;
        for (key, entry) in g.store.map() {
            total = total.saturating_add(29).saturating_add(key.len());
            if let Some(val) = &entry.value {
                total = total.saturating_add(5).saturating_add(val.byte_len());
            }
        }
        total
    }

    /// Capture a point-in-time frozen snapshot with O(1) `Arc::clone` per value so
    /// serialization can run off the Raft actor thread.
    pub fn capture_snapshot(&self) -> FrozenDict {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let entries_map = g.store.map();
        let mut estimated_bytes = 24usize;
        let mut entries = Vec::with_capacity(entries_map.len());
        for (key, entry) in entries_map {
            estimated_bytes = estimated_bytes.saturating_add(29).saturating_add(key.len());
            if let Some(val) = &entry.value {
                estimated_bytes = estimated_bytes
                    .saturating_add(5)
                    .saturating_add(val.byte_len());
            }
            entries.push(FrozenDictEntry {
                key: key.clone(),
                version: entry.version,
                hlc_ms: entry.hlc_ms,
                logical: entry.logical,
                region_id: entry.region_id,
                value: entry.value.clone(),
            });
        }
        FrozenDict {
            version: g.version,
            last_hlc_ms: g.last_hlc_ms,
            last_logical: g.last_logical,
            entries,
            estimated_bytes,
        }
    }

    /// Encode canonical self-contained binary state for Raft snapshotting.
    pub fn encode_snapshot(
        &self,
        spiller: &BlobSpiller,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.capture_snapshot().encode(spiller, w)
    }

    /// Restore dictionary state from a snapshot produced by [`Self::encode_snapshot`].
    /// Drops any derived scan index.
    pub fn restore_snapshot(
        &self,
        spiller: &BlobSpiller,
        r: &mut BinReader<'_>,
    ) -> Result<(), DataError> {
        let version = r.read_u64()?;
        let last_hlc_ms = r.read_u64()?;
        let last_logical = r.read_u32()?;
        let count = r.read_checked_count(29)?;
        let mut entries = HashMap::with_capacity_and_hasher(count, FastBuildHasher::new());
        let mut live_len = 0u64;
        for _ in 0..count {
            let key = r.read_bytes_vec()?;
            let entry_ver = r.read_u64()?;
            let hlc_ms = r.read_u64()?;
            let logical = r.read_u32()?;
            let region_id = r.read_u32()?;
            let present = r.read_bool_u8("present")?;
            let value = if present {
                live_len += 1;
                Some(spiller.decode_wal_value(r)?)
            } else {
                None
            };
            entries.insert(
                key,
                DictEntry {
                    value,
                    version: entry_ver,
                    hlc_ms,
                    logical,
                    region_id,
                },
            );
        }

        let old_index = {
            let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
            g.version = version;
            g.last_hlc_ms = last_hlc_ms;
            g.last_logical = last_logical;
            g.dirty_gen = 0;
            g.dirty_keys.clear();
            let old = g.store.replace_all(entries, live_len);
            self.has_scan_index.store(false, Ordering::Release);
            old
        };
        drop(old_index);
        Ok(())
    }
}

struct FrozenDictEntry {
    key: Vec<u8>,
    version: u64,
    hlc_ms: u64,
    logical: u32,
    region_id: u32,
    value: Option<StoredValue>,
}

/// Point-in-time frozen snapshot of a [`DictObject`] captured with O(1) `Arc::clone` value
/// handles so serialization can execute off the Raft actor thread.
pub struct FrozenDict {
    version: u64,
    last_hlc_ms: u64,
    last_logical: u32,
    entries: Vec<FrozenDictEntry>,
    estimated_bytes: usize,
}

impl FrozenDict {
    /// Estimated serialized byte length of this frozen dict snapshot.
    #[inline]
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes
    }

    /// Encode this frozen dict into the canonical `RVDS` v3 dict body format.
    pub fn encode(mut self, spiller: &BlobSpiller, w: &mut BinWriter) -> Result<(), DataError> {
        w.write_u64(self.version);
        w.write_u64(self.last_hlc_ms);
        w.write_u32(self.last_logical);
        self.entries.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        w.write_u32(self.entries.len() as u32);
        for entry in &self.entries {
            w.write_bytes(&entry.key);
            w.write_u64(entry.version);
            w.write_u64(entry.hlc_ms);
            w.write_u32(entry.logical);
            w.write_u32(entry.region_id);
            match &entry.value {
                Some(val) => {
                    w.write_u8(1);
                    spiller.encode_wal_value(val, true, w)?;
                }
                None => {
                    w.write_u8(0);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rvisor_blob::MemoryStore;

    use super::*;
    use crate::catalog::DEFAULT_BLOB_SPILL_THRESHOLD;
    use crate::proto::DictScanResp;

    fn test_spiller() -> BlobSpiller {
        BlobSpiller::new(Arc::new(MemoryStore::new()), DEFAULT_BLOB_SPILL_THRESHOLD)
    }

    fn scan_page(
        dict: &DictObject,
        prefix: &[u8],
        after_key: Option<&[u8]>,
        limit: u32,
        preview_bytes: u32,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> DictScanResp {
        let mut out = BinWriter::new();
        dict.scan_into_writer(
            prefix,
            after_key,
            limit,
            preview_bytes,
            now_ms,
            spiller,
            &mut out,
        )
        .expect("scan_into_writer");
        let mut r = BinReader::new(out.as_slice());
        let done = r.read_bool_u8("done").unwrap();
        let dict_version = r.read_u64().unwrap();
        let live_len = r.read_u64().unwrap();
        let count = r.read_checked_count(24).unwrap();
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(crate::proto::DictScanEntry {
                key: r.read_bytes_vec().unwrap(),
                version: r.read_u64().unwrap(),
                value_len: r.read_u64().unwrap(),
                preview: r.read_bytes_vec().unwrap(),
            });
        }
        r.finish().unwrap();
        DictScanResp {
            done,
            dict_version,
            live_len,
            entries,
        }
    }

    fn begin_build(dict: &DictObject) -> BTreeSet<Box<[u8]>> {
        let mut g = dict.inner.write().unwrap();
        g.store.begin_scan_index_build();
        let (arena, ends) = live_key_arena(&g.store);
        build_btree_from_arena(&arena, &ends)
    }

    fn inline(b: &[u8]) -> StoredValue {
        StoredValue::Inline(Arc::from(b))
    }

    #[test]
    fn dict_scan_build_delta_replays_concurrent_writes_deterministically() {
        let spiller = test_spiller();
        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(
            vec![
                (b"k1".to_vec(), inline(b"v1")),
                (b"k2".to_vec(), inline(b"v2")),
                (b"k3".to_vec(), inline(b"v3")),
            ],
            100,
        );

        // Simulate Phase 1 + Phase 2 snapshot taken while Building is active.
        let set = begin_build(&dict);

        // Concurrent writes while Phase 3 runs outside the lock:
        // - add k4, delete k2, overwrite k1, add+delete k5, delete+re-put k3.
        dict.put_batch(
            vec![
                (b"k4".to_vec(), inline(b"v4")),
                (b"k1".to_vec(), inline(b"v1-new")),
                (b"k5".to_vec(), inline(b"v5")),
            ],
            101,
        );
        dict.delete_batch(&[b"k2".to_vec(), b"k5".to_vec(), b"k3".to_vec()], 102);
        dict.put_batch(vec![(b"k3".to_vec(), inline(b"v3-resurrected"))], 103);

        // Phase 4: apply delta and install.
        dict.install_scan_index_build(set, 104);

        let resp = scan_page(&dict, b"", None, 10, 64, 104, &spiller);
        assert!(resp.done);
        let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
        assert_eq!(keys, vec![b"k1".to_vec(), b"k3".to_vec(), b"k4".to_vec()]);
        assert_eq!(dict.scan_index_stats().index_len, 3);
    }

    #[test]
    fn dict_scan_build_delta_handles_concurrent_clear_and_writes() {
        let spiller = test_spiller();
        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(
            vec![
                (b"old1".to_vec(), inline(b"v")),
                (b"old2".to_vec(), inline(b"v")),
            ],
            100,
        );

        let set = begin_build(&dict);

        dict.clear(101);
        dict.put_batch(vec![(b"after_clear".to_vec(), inline(b"v"))], 102);

        dict.install_scan_index_build(set, 103);

        let resp = scan_page(&dict, b"", None, 10, 64, 103, &spiller);
        assert!(resp.done);
        let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
        assert_eq!(keys, vec![b"after_clear".to_vec()]);
    }

    #[test]
    fn dict_scan_index_drops_after_idle_period_when_clock_steps_back() {
        let spiller = test_spiller();
        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(vec![(b"k".to_vec(), inline(b"v"))], 1_000_000);
        scan_page(&dict, b"", None, 10, 0, 1_000_000, &spiller);
        assert!(dict.has_scan_index());

        assert!(!dict.drop_index_if_idle(500_000, 60_000));
        assert!(!dict.drop_index_if_idle(559_999, 60_000));
        assert!(dict.drop_index_if_idle(560_000, 60_000));
        assert!(!dict.has_scan_index());
    }

    #[test]
    fn dict_scan_index_idle_period_is_not_shortened_by_an_older_scan_time() {
        let spiller = test_spiller();
        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(vec![(b"k".to_vec(), inline(b"v"))], 100);
        scan_page(&dict, b"", None, 10, 0, 50_000, &spiller);
        scan_page(&dict, b"", None, 10, 0, 10_000, &spiller);

        assert!(!dict.drop_index_if_idle(109_999, 60_000));
        assert!(dict.drop_index_if_idle(110_000, 60_000));
    }

    #[test]
    fn dict_scan_index_idle_period_is_not_shortened_by_a_stale_tick() {
        let spiller = test_spiller();
        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(vec![(b"k".to_vec(), inline(b"v"))], 100);
        scan_page(&dict, b"", None, 10, 0, 100_000, &spiller);
        scan_page(&dict, b"", None, 10, 0, 159_990, &spiller);

        assert!(!dict.drop_index_if_idle(100_000, 60_000));
        assert!(!dict.drop_index_if_idle(160_000, 60_000));
        assert!(!dict.drop_index_if_idle(219_989, 60_000));
        assert!(dict.drop_index_if_idle(219_990, 60_000));
    }

    #[test]
    fn dict_scan_index_idle_period_is_not_shortened_by_a_tick_one_period_behind() {
        let spiller = test_spiller();
        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(vec![(b"k".to_vec(), inline(b"v"))], 100);
        scan_page(&dict, b"", None, 10, 0, 100_000, &spiller);

        // Exactly one idle period behind the last scan: not a clock step, nothing is rewound.
        assert!(!dict.drop_index_if_idle(40_000, 60_000));
        assert!(!dict.drop_index_if_idle(159_999, 60_000));
        assert!(dict.drop_index_if_idle(160_000, 60_000));
    }

    #[test]
    fn dict_scan_restore_snapshot_drops_a_warm_index() {
        let spiller = test_spiller();
        let source = DictObject::new(Consistency::Regional, 1);
        source.put_batch(
            vec![
                (b"new1".to_vec(), inline(b"v")),
                (b"new2".to_vec(), inline(b"v")),
            ],
            100,
        );
        let mut snap = BinWriter::new();
        source.encode_snapshot(&spiller, &mut snap).unwrap();

        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(
            vec![
                (b"old1".to_vec(), inline(b"v")),
                (b"old2".to_vec(), inline(b"v")),
                (b"old3".to_vec(), inline(b"v")),
            ],
            100,
        );
        scan_page(&dict, b"", None, 10, 0, 101, &spiller);
        assert!(dict.has_scan_index());

        dict.restore_snapshot(&spiller, &mut BinReader::new(snap.as_slice()))
            .unwrap();
        assert!(!dict.has_scan_index());
        assert!(!dict.scan_index_stats().has_index);

        let resp = scan_page(&dict, b"", None, 10, 0, 102, &spiller);
        assert!(resp.done);
        let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
        assert_eq!(keys, vec![b"new1".to_vec(), b"new2".to_vec()]);
        assert_eq!(dict.scan_index_stats().builds, 2);
    }

    #[test]
    fn dict_scan_build_raced_by_snapshot_restore_rebuilds_under_the_write_lock() {
        let spiller = test_spiller();
        let source = DictObject::new(Consistency::Regional, 1);
        source.put_batch(vec![(b"new1".to_vec(), inline(b"v"))], 100);
        let mut snap = BinWriter::new();
        source.encode_snapshot(&spiller, &mut snap).unwrap();

        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(
            vec![
                (b"old1".to_vec(), inline(b"v")),
                (b"old2".to_vec(), inline(b"v")),
            ],
            100,
        );
        let stale = begin_build(&dict);
        dict.restore_snapshot(&spiller, &mut BinReader::new(snap.as_slice()))
            .unwrap();
        dict.install_scan_index_build(stale, 101);
        assert!(dict.has_scan_index());
        let stats = dict.scan_index_stats();
        assert!(stats.has_index);
        assert_eq!(stats.index_len, 1);
        assert_eq!(stats.builds, 1);

        let resp = scan_page(&dict, b"", None, 10, 0, 101, &spiller);
        assert!(resp.done);
        let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
        assert_eq!(keys, vec![b"new1".to_vec()]);
        assert_eq!(dict.scan_index_stats().builds, 1);
    }

    #[test]
    fn dict_scan_build_delta_overflow_rebuilds_under_the_write_lock() {
        let spiller = test_spiller();
        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(vec![(b"zzzz".to_vec(), inline(b"v"))], 100);
        let stale = begin_build(&dict);
        let burst: Vec<(Vec<u8>, StoredValue)> = (0..=MAX_SCAN_BUILD_OPS as u32)
            .map(|i| (i.to_be_bytes().to_vec(), inline(b"v")))
            .collect();
        dict.put_batch(burst, 101);
        dict.install_scan_index_build(stale, 102);

        let stats = dict.scan_index_stats();
        assert!(stats.has_index);
        assert_eq!(stats.index_len, MAX_SCAN_BUILD_OPS + 2);
        let resp = scan_page(&dict, b"", None, 2, 0, 102, &spiller);
        assert!(!resp.done);
        let keys: Vec<Vec<u8>> = resp.entries.into_iter().map(|e| e.key).collect();
        assert_eq!(keys, vec![vec![0, 0, 0, 0], vec![0, 0, 0, 1]]);
    }
}
