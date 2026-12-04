//! Encapsulates the hash map, `live_len`, and derived ordered `DictScan` index behind private
//! fields so no mutation path in `DictInner` or `DictObject` can modify the map without keeping
//! `live_len` and `scan_index` in step.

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
    /// ordered scan index. Returns `Some((old_version, old_expires_at_ms))` if the key was
    /// already live before the insert.
    #[inline]
    pub(super) fn insert_live(&mut self, key: Vec<u8>, entry: DictEntry) -> Option<(u64, u64)> {
        debug_assert!(entry.value.is_some());
        match self.map.entry(key) {
            Entry::Occupied(mut occ) => {
                let existing = occ.get_mut();
                let prev_live = existing
                    .value
                    .is_some()
                    .then_some((existing.version, existing.expires_at_ms));
                *existing = entry;
                if prev_live.is_none() {
                    self.live_len += 1;
                    self.scan_index
                        .on_key_added(occ.key(), &mut self.index_mutations);
                }
                prev_live
            }
            Entry::Vacant(vac) => {
                self.live_len += 1;
                self.scan_index
                    .on_key_added(vac.key(), &mut self.index_mutations);
                vac.insert(entry);
                None
            }
        }
    }

    /// Insert or overwrite an entry that may be live (`Some`) or a tombstone (`None`), used
    /// by CRDT LWW delta merge. Returns `Some((old_version, old_expires_at_ms))` if the key
    /// was live before the upsert.
    #[inline]
    pub(super) fn upsert_entry(&mut self, key: Vec<u8>, entry: DictEntry) -> Option<(u64, u64)> {
        let now_live = entry.value.is_some();
        match self.map.entry(key) {
            Entry::Occupied(mut occ) => {
                let existing = occ.get_mut();
                let prev_live = existing
                    .value
                    .is_some()
                    .then_some((existing.version, existing.expires_at_ms));
                let was_live = prev_live.is_some();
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
                prev_live
            }
            Entry::Vacant(vac) => {
                if now_live {
                    self.live_len += 1;
                    self.scan_index
                        .on_key_added(vac.key(), &mut self.index_mutations);
                }
                vac.insert(entry);
                None
            }
        }
    }

    /// Delete a key: in `Regional` mode records `tombstone` (`Some`), otherwise removes the
    /// entry (`None`). Returns `Some((old_version, old_expires_at_ms))` if the key was live
    /// before the delete.
    #[inline]
    pub(super) fn delete_key(
        &mut self,
        key: &[u8],
        tombstone: Option<DictEntry>,
    ) -> Option<(u64, u64)> {
        match tombstone {
            Some(tomb) => {
                debug_assert!(tomb.value.is_none());
                if let Some(existing) = self.map.get_mut(key) {
                    let prev_live = existing
                        .value
                        .is_some()
                        .then_some((existing.version, existing.expires_at_ms));
                    *existing = tomb;
                    if prev_live.is_some() {
                        self.live_len -= 1;
                        self.scan_index
                            .on_key_removed(key, &mut self.index_mutations);
                    }
                    prev_live
                } else {
                    self.map.insert(key.to_vec(), tomb);
                    None
                }
            }
            None => {
                if let Some(old) = self.map.remove(key)
                    && old.value.is_some()
                {
                    self.live_len -= 1;
                    self.scan_index
                        .on_key_removed(key, &mut self.index_mutations);
                    Some((old.version, old.expires_at_ms))
                } else {
                    None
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
                entry.expires_at_ms = 0;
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
