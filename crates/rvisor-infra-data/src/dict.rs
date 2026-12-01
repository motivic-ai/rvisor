//! High-throughput `Dict` primitive with per-object `RwLock`, zero-dependency fast keyed hashing,
//! optimistic concurrency transactions (`DictTx`), CAS, and LWW-Element-Map CRDT cross-region merge.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::RwLock;

use rvisor_blob::BlobId;

use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{
    BinReader, BinWriter, Consistency, DictCasResp, DictDeltaEntry, DictKeysResp, DictTxWrite,
    MAX_DATA_FRAME_LEN, MAX_DICT_SCAN_LIMIT, MAX_DICT_SCAN_PREVIEW_BYTES,
};
use crate::util::FastBuildHasher;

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

#[derive(Clone, Debug)]
struct DictEntry {
    /// `None` represents a CRDT tombstone.
    value: Option<StoredValue>,
    version: u64,
    hlc_ms: u64,
    logical: u32,
    region_id: u32,
}

struct ScanCandidate<'a> {
    key: &'a [u8],
    entry: &'a DictEntry,
}

impl Eq for ScanCandidate<'_> {}

impl PartialEq for ScanCandidate<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Ord for ScanCandidate<'_> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(other.key)
    }
}

impl PartialOrd for ScanCandidate<'_> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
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
    /// Monotonic generation incremented on every local Regional mutation so concurrent writes
    /// during cross-region `SyncDictDelta` RPCs are never cleared prematurely.
    dirty_gen: u64,
    entries: HashMap<Vec<u8>, DictEntry, FastBuildHasher>,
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
        let old = self.entries.insert(
            key,
            DictEntry {
                value: Some(value),
                version,
                hlc_ms: hlc.0,
                logical: hlc.1,
                region_id: self.region_id,
            },
        );
        if !old.is_some_and(|e| e.value.is_some()) {
            self.live_len += 1;
        }
        if let Some(key) = dirty_key {
            self.dirty_gen += 1;
            let write_gen = self.dirty_gen;
            self.dirty_keys.insert(key, write_gen);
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
            self.dirty_gen += 1;
            let write_gen = self.dirty_gen;
            self.dirty_keys.insert(key.to_vec(), write_gen);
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
                dirty_gen: 0,
                entries: HashMap::with_hasher(FastBuildHasher::new()),
                dirty_keys: HashMap::with_hasher(FastBuildHasher::new()),
            }),
        }
    }

    /// Collect all live spilled [`BlobId`]s referenced by this dictionary (GC root enumeration).
    pub fn collect_live_blobs(&self, out: &mut HashSet<BlobId>) {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        for entry in g.entries.values() {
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
            let mut any_spilled = false;
            let mut wire_bytes = 4usize; // count: u32
            for &k in keys {
                let entry_wire = if let Some(entry) = g.entries.get(k)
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
            g.entries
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

    /// Validate OCC `DictTx` read checks WITHOUT mutating the dictionary.
    pub fn validate_tx(&self, read_checks: &[(Vec<u8>, u64)]) -> Result<(), DataError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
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

    /// Key-cursor paginated scan over live entries matching `prefix` strictly above `after_key`,
    /// ascending in byte order. Performs one pass over the hash map under the read lock using a
    /// bounded max-heap of size `limit`, copies the selected page under the lock, and resolves any
    /// spilled preview ranges after releasing the read lock.
    pub fn scan_into_writer(
        &self,
        prefix: &[u8],
        after_key: Option<&[u8]>,
        limit: u32,
        preview_bytes: u32,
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

        let deferred: Option<DeferredScanPage>;
        {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let dict_version = g.version;
            let live_len = g.live_len;

            let mut heap: BinaryHeap<ScanCandidate<'_>> = BinaryHeap::with_capacity(lim);
            let mut has_more = false;
            for (k, entry) in &g.entries {
                if entry.value.is_none() {
                    continue;
                }
                let k_slice = k.as_slice();
                if !k_slice.starts_with(prefix) {
                    continue;
                }
                if let Some(after) = after_key
                    && k_slice <= after
                {
                    continue;
                }
                if heap.len() < lim {
                    heap.push(ScanCandidate {
                        key: k_slice,
                        entry,
                    });
                } else {
                    has_more = true;
                    if let Some(top) = heap.peek()
                        && k_slice < top.key
                    {
                        *heap.peek_mut().expect("heap is non-empty") = ScanCandidate {
                            key: k_slice,
                            entry,
                        };
                    }
                }
            }

            let selected = heap.into_sorted_vec();
            // Response header: done(1) + dict_version(8) + live_len(8) + count(4) = 21 bytes.
            let mut wire_bytes = 21usize;
            let mut take_count = 0usize;
            let mut any_spilled_preview = false;
            for cand in &selected {
                let val = cand
                    .entry
                    .value
                    .as_ref()
                    .expect("scan filtered to live entries");
                let preview_len = preview_cap.min(val.byte_len());
                // Entry: key_len(4) + key + version(8) + value_len(8) + preview_len(4) + preview.
                let entry_wire = 24usize
                    .saturating_add(cand.key.len())
                    .saturating_add(preview_len);
                if wire_bytes.saturating_add(entry_wire) > max_frame {
                    if take_count == 0 {
                        return Err(DataError::InvalidFrame(format!(
                            "DictScan entry exceeds max frame size {MAX_DATA_FRAME_LEN}"
                        )));
                    }
                    has_more = true;
                    break;
                }
                wire_bytes += entry_wire;
                take_count += 1;
                if preview_len > 0 && val.is_spilled() {
                    any_spilled_preview = true;
                }
            }

            let done = !has_more;
            if !any_spilled_preview {
                out.reserve(wire_bytes);
                out.write_u8(u8::from(done));
                out.write_u64(dict_version);
                out.write_u64(live_len);
                out.write_u32(take_count as u32);
                for cand in &selected[..take_count] {
                    let val = cand
                        .entry
                        .value
                        .as_ref()
                        .expect("scan filtered to live entries");
                    out.write_bytes(cand.key);
                    out.write_u64(cand.entry.version);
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

            let mut snap = Vec::with_capacity(take_count);
            for cand in &selected[..take_count] {
                let val = cand
                    .entry
                    .value
                    .as_ref()
                    .expect("scan filtered to live entries");
                snap.push((cand.key.to_vec(), cand.entry.version, val.clone()));
            }
            deferred = Some(DeferredScanPage {
                done,
                dict_version,
                live_len,
                entries: snap,
            });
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
            .live_len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn version(&self) -> u64 {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).version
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

    /// Snapshot `(dirty_gen, dirty_deltas)` BEFORE cross-region RPCs so concurrent writes made
    /// during the RPC retain `gen > snap_gen` when [`Self::clear_dirty_up_to`] is called.
    pub fn export_dirty_deltas_with_gen(
        &self,
        spiller: &BlobSpiller,
    ) -> Result<(u64, Vec<DictDeltaEntry>), DataError> {
        let (snap_gen, snapshot): (u64, Vec<(Vec<u8>, DictEntry)>) = {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let snap_gen = g.dirty_gen;
            let snap = g
                .dirty_keys
                .keys()
                .filter_map(|k| g.entries.get(k).cloned().map(|e| (k.clone(), e)))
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
                g.entries.keys().cloned().collect()
            } else {
                g.dirty_keys.keys().cloned().collect()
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

    /// Check whether any incoming delta would win LWW merge (read-only check for WAL ordering).
    pub fn would_merge_any(&self, deltas: &[DictDeltaEntry]) -> bool {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        deltas.iter().any(|d| {
            let incoming_ts = (d.hlc_ms, d.logical, d.region_id);
            match g.entries.get(&d.key) {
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

    /// Estimate the serialized byte size produced by [`Self::encode_snapshot`].
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut total = 24usize;
        for (key, entry) in &g.entries {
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
        let mut estimated_bytes = 24usize;
        let mut entries = Vec::with_capacity(g.entries.len());
        for (key, entry) in &g.entries {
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

        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.version = version;
        g.live_len = live_len;
        g.last_hlc_ms = last_hlc_ms;
        g.last_logical = last_logical;
        g.dirty_gen = 0;
        g.dirty_keys.clear();
        g.entries = entries;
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
