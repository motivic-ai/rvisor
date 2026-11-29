//! High-throughput `Dict` primitive with per-object `RwLock`, zero-dependency fast keyed hashing,
//! optimistic concurrency transactions (`DictTx`), CAS, and LWW-Element-Map CRDT cross-region merge.

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{
    BinWriter, Consistency, DictCasResp, DictDeltaEntry, DictKeysResp, DictTxWrite,
};
use crate::util::FastBuildHasher;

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
    live_len: u64,
    last_hlc_ms: u64,
    last_logical: u32,
    entries: HashMap<Vec<u8>, DictEntry, FastBuildHasher>,
    dirty_keys: HashSet<Vec<u8>, FastBuildHasher>,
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
        let was_live = self.entries.get(&key).is_some_and(|e| e.value.is_some());
        if !was_live {
            self.live_len += 1;
        }
        self.entries.insert(
            key.clone(),
            DictEntry {
                value: Some(value),
                version,
                hlc_ms: hlc.0,
                logical: hlc.1,
                region_id: self.region_id,
            },
        );
        if self.consistency == Consistency::Regional {
            self.dirty_keys.insert(key);
        }
    }

    fn delete_internal(&mut self, key: &[u8], version: u64, hlc: (u64, u32)) -> bool {
        let was_live = self.entries.get(key).is_some_and(|e| e.value.is_some());
        if was_live {
            self.live_len -= 1;
        }
        if self.consistency == Consistency::Regional {
            // Keep tombstone so deletions converge across regions.
            self.entries.insert(
                key.to_vec(),
                DictEntry {
                    value: None,
                    version,
                    hlc_ms: hlc.0,
                    logical: hlc.1,
                    region_id: self.region_id,
                },
            );
            self.dirty_keys.insert(key.to_vec());
        } else {
            self.entries.remove(key);
        }
        was_live
    }
}

/// Thread-safe KV dictionary supporting concurrent reads, serialized writes, CAS, OCC transactions,
/// and LWW-Element-Map CRDT delta sync.
pub struct DictObject {
    inner: RwLock<DictInner>,
}

impl std::fmt::Debug for DictObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("DictObject")
            .field("consistency", &g.consistency)
            .field("region_id", &g.region_id)
            .field("version", &g.version)
            .field("live_len", &g.live_len)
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
                live_len: 0,
                last_hlc_ms: 0,
                last_logical: 0,
                entries: HashMap::with_hasher(FastBuildHasher::new()),
                dirty_keys: HashSet::with_hasher(FastBuildHasher::new()),
            }),
        }
    }

    /// Batched `DictGet` encoding directly into `out`.
    pub fn get_batch_into_writer(
        &self,
        keys: &[&[u8]],
        spiller: &BlobSpiller,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let deferred: Option<Vec<Option<(u64, StoredValue)>>>;
        {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let mut any_spilled = false;
            for &k in keys {
                if let Some(entry) = g.entries.get(k)
                    && let Some(ref val) = entry.value
                    && val.is_spilled()
                {
                    any_spilled = true;
                    break;
                }
            }
            if !any_spilled {
                out.write_u32(keys.len() as u32);
                for &k in keys {
                    if let Some(entry) = g.entries.get(k)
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
                if let Some(entry) = g.entries.get(k)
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
            out.write_u32(snap.len() as u32);
            for item in snap {
                match item {
                    Some((ver, val)) => {
                        out.write_u8(1);
                        out.write_u64(ver);
                        spiller.write_resolved_bytes(&val, out)?;
                    }
                    None => out.write_u8(0),
                }
            }
        }
        Ok(())
    }

    /// Batched `DictPut`. Returns `(new_version, written_count)`.
    pub fn put_batch(&self, pairs: Vec<(Vec<u8>, StoredValue)>, now_ms: u64) -> (u64, u32) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if pairs.is_empty() {
            return (g.version, 0);
        }
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        let written = pairs.len() as u32;
        for (k, v) in pairs {
            g.put_internal(k, v, ver, hlc);
        }
        (ver, written)
    }

    /// Batched `DictDelete`. Returns `(deleted_count, version)`.
    pub fn delete_batch(&self, keys: &[Vec<u8>], now_ms: u64) -> (u32, u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if keys.is_empty() {
            return (0, g.version);
        }
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        let mut deleted = 0u32;
        for k in keys {
            if g.delete_internal(k, ver, hlc) {
                deleted += 1;
            }
        }
        (deleted, ver)
    }

    /// Atomic compare-and-swap on a single key.
    pub fn cas(
        &self,
        key: Vec<u8>,
        expected: Option<&[u8]>,
        new_value: Option<Vec<u8>>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictCasResp, DataError> {
        // Pre-spill candidate value outside write lock if it exceeds threshold.
        let stored_new = match new_value {
            Some(ref bytes) => Some(spiller.store_slice(bytes)?),
            None => None,
        };

        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let (cur_bytes, cur_ver) = match g.entries.get(&key) {
            Some(entry) if entry.value.is_some() => {
                let bytes = spiller.resolve_to_vec(entry.value.as_ref().unwrap())?;
                (Some(bytes), entry.version)
            }
            _ => (None, 0),
        };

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
        // Pre-spill any large values outside the write lock.
        enum PreparedWrite {
            Put(Vec<u8>, StoredValue),
            Delete(Vec<u8>),
        }
        let mut prepared = Vec::with_capacity(writes.len());
        for w in writes {
            match w {
                DictTxWrite::Put { key, value } => {
                    prepared.push(PreparedWrite::Put(key, spiller.store_owned(value)?));
                }
                DictTxWrite::Delete { key } => {
                    prepared.push(PreparedWrite::Delete(key));
                }
            }
        }

        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        for (key, expected_ver) in read_checks {
            let actual_ver = g
                .entries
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
                PreparedWrite::Put(k, v) => g.put_internal(k, v, ver, hlc),
                PreparedWrite::Delete(k) => {
                    g.delete_internal(&k, ver, hlc);
                }
            }
        }
        Ok(ver)
    }

    /// Paginated prefix scan over live keys sorted lexicographically.
    pub fn keys(&self, prefix: &[u8], cursor: u64, limit: u32) -> DictKeysResp {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut matching: Vec<&[u8]> = g
            .entries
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
        let end = start.saturating_add(lim).min(matching.len());
        let keys: Vec<Vec<u8>> = matching[start..end].iter().map(|s| s.to_vec()).collect();
        let next_cursor = end as u64;
        let done = end >= matching.len();
        DictKeysResp {
            next_cursor,
            done,
            total_len,
            keys,
        }
    }

    pub fn len(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .live_len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Clear all live keys (recording tombstones in `Regional` mode so deletes converge).
    pub fn clear(&self, now_ms: u64) -> (u64, u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let cleared = g.live_len;
        if cleared == 0 {
            return (0, g.version);
        }
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        if g.consistency == Consistency::Regional {
            let live_keys: Vec<Vec<u8>> = g
                .entries
                .iter()
                .filter(|(_, e)| e.value.is_some())
                .map(|(k, _)| k.clone())
                .collect();
            for k in live_keys {
                g.delete_internal(&k, ver, hlc);
            }
        } else {
            g.entries.clear();
            g.live_len = 0;
        }
        (cleared, ver)
    }

    /// Update local cached state for a remote-homed `Global` dict after a forwarded read/write.
    pub fn apply_cache_put(&self, key: Vec<u8>, value: StoredValue, version: u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let was_live = g.entries.get(&key).is_some_and(|e| e.value.is_some());
        if !was_live {
            g.live_len += 1;
        }
        g.version = g.version.max(version);
        let region_id = g.region_id;
        g.entries.insert(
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
        if let Some(old) = g.entries.remove(key)
            && old.value.is_some()
        {
            g.live_len -= 1;
        }
    }

    pub fn has_dirty_deltas(&self) -> bool {
        !self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .dirty_keys
            .is_empty()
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
                g.entries.keys().cloned().collect()
            } else {
                g.dirty_keys.iter().cloned().collect()
            };
            if clear_dirty {
                g.dirty_keys.clear();
            }
            keys.into_iter()
                .filter_map(|k| g.entries.get(&k).cloned().map(|e| (k, e)))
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
            let should_apply = match g.entries.get(&key) {
                None => true,
                Some(existing) => incoming_ts > existing.lww_key(),
            };
            if should_apply {
                let was_live = g.entries.get(&key).is_some_and(|e| e.value.is_some());
                let now_live = value.is_some();
                match (was_live, now_live) {
                    (false, true) => g.live_len += 1,
                    (true, false) => g.live_len -= 1,
                    _ => {}
                }
                let ver = g.bump_version();
                g.entries.insert(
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
}
