//! Working-set fault recorder, `IndexKind::WorkingSetList` codec, and background prefetch engine
//! (M4 Package P6).
//!
//! Records unique `(BlobId, offset, len)` ranges accessed during a sandbox's warm-up window in
//! exact first-touch order, encodes them into an [`rvisor_blob::IndexEnvelope`] of kind
//! [`IndexKind::WorkingSetList`] with every referenced [`BlobId`] listed in `envelope.refs` (so
//! garbage collection and replication traverse the graph from headers alone), and drives
//! background prefetch into [`PagerCache`] on spawn.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use rvisor_blob::{
    BlobId, BlobMeta, BlobStore, DEFAULT_LEAF_SIZE, IndexEnvelope, IndexKind, LeafManifest,
};

use crate::cache::{PagerBlobStore, PagerCache};
use crate::error::PagerError;
use crate::proto::PrefetchRange;

/// Current binary payload version for [`WorkingSetList`] envelopes.
pub const WORKING_SET_LIST_VERSION: u16 = 1;

/// Fixed payload header size (`version: u16 + flags: u16 + entry_count: u32`).
const WS_HEADER_LEN: usize = 8;

/// Fixed per-entry payload size (`ref_idx: u32 + offset: u64 + len: u64`).
const WS_ENTRY_LEN: usize = 20;

/// Records unique `(BlobId, offset, len)` fault ranges in first-touch order.
#[derive(Clone, Debug, Default)]
pub struct WorkingSetRecorder {
    seen: HashSet<(BlobId, u64, u64)>,
    entries: Vec<PrefetchRange>,
}

impl WorkingSetRecorder {
    /// Create an empty [`WorkingSetRecorder`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a faulted range `(blob_id, offset, len)`.
    ///
    /// Returns `true` if this range was not previously recorded; duplicates are ignored while
    /// preserving exact first-touch order.
    pub fn record(&mut self, blob_id: BlobId, offset: u64, len: u64) -> bool {
        if self.seen.insert((blob_id, offset, len)) {
            self.entries.push(PrefetchRange {
                blob_id,
                offset,
                len,
            });
            true
        } else {
            false
        }
    }

    /// Number of unique ranges recorded so far.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no ranges have been recorded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Borrow the recorded ranges in first-touch order.
    pub fn entries(&self) -> &[PrefetchRange] {
        &self.entries
    }

    /// Clone the current recorded ranges into a [`WorkingSetList`] without consuming the recorder.
    pub fn snapshot(&self) -> WorkingSetList {
        WorkingSetList {
            entries: self.entries.clone(),
        }
    }

    /// Consume the recorder and produce a [`WorkingSetList`].
    pub fn finish(self) -> WorkingSetList {
        WorkingSetList {
            entries: self.entries,
        }
    }
}

/// Ordered working-set range list persisted as an [`IndexKind::WorkingSetList`] index blob.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkingSetList {
    pub entries: Vec<PrefetchRange>,
}

impl WorkingSetList {
    /// Construct a [`WorkingSetList`] from ordered [`PrefetchRange`] entries.
    pub fn new(entries: Vec<PrefetchRange>) -> Self {
        Self { entries }
    }

    /// Encode this working set into an [`IndexEnvelope`] of kind [`IndexKind::WorkingSetList`],
    /// placing every unique referenced [`BlobId`] into `envelope.refs` and `(ref_idx, offset, len)`
    /// tuples in `envelope.payload`.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, PagerError> {
        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_index: HashMap<BlobId, u32> = HashMap::new();

        let entry_count = u32::try_from(self.entries.len()).map_err(|_| {
            PagerError::InvalidRequest("working set entry count exceeds u32::MAX".into())
        })?;
        let mut payload = Vec::with_capacity(WS_HEADER_LEN + self.entries.len() * WS_ENTRY_LEN);
        payload.extend_from_slice(&WORKING_SET_LIST_VERSION.to_le_bytes());
        payload.extend_from_slice(&0u16.to_le_bytes()); // reserved flags
        payload.extend_from_slice(&entry_count.to_le_bytes());

        for entry in &self.entries {
            let idx = match ref_index.get(&entry.blob_id) {
                Some(&i) => i,
                None => {
                    let i = u32::try_from(refs.len()).map_err(|_| {
                        PagerError::InvalidRequest(
                            "working set unique blob count exceeds u32".into(),
                        )
                    })?;
                    refs.push(entry.blob_id);
                    ref_index.insert(entry.blob_id, i);
                    i
                }
            };
            payload.extend_from_slice(&idx.to_le_bytes());
            payload.extend_from_slice(&entry.offset.to_le_bytes());
            payload.extend_from_slice(&entry.len.to_le_bytes());
        }

        Ok(IndexEnvelope::new(IndexKind::WorkingSetList, refs, payload))
    }

    /// Decode a [`WorkingSetList`] from an [`IndexEnvelope`], validating kind, version, flags,
    /// `ref_idx` bounds, and absence of trailing bytes.
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, PagerError> {
        if env.kind != IndexKind::WorkingSetList {
            return Err(PagerError::Protocol(format!(
                "expected IndexKind::WorkingSetList, got {:?}",
                env.kind
            )));
        }
        let payload = &env.payload;
        if payload.len() < WS_HEADER_LEN {
            return Err(PagerError::Protocol(format!(
                "working set payload too short: expected >= {WS_HEADER_LEN}, got {}",
                payload.len()
            )));
        }

        let version = u16::from_le_bytes([payload[0], payload[1]]);
        if version != WORKING_SET_LIST_VERSION {
            return Err(PagerError::UnsupportedVersion {
                found: version,
                min: WORKING_SET_LIST_VERSION,
                max: WORKING_SET_LIST_VERSION,
            });
        }
        let flags = u16::from_le_bytes([payload[2], payload[3]]);
        if flags != 0 {
            return Err(PagerError::Protocol(format!(
                "non-zero working set payload flags: {flags:#x}"
            )));
        }
        let entry_count = u32::from_le_bytes(payload[4..8].try_into().expect("4 bytes")) as usize;
        let expected_len = entry_count
            .checked_mul(WS_ENTRY_LEN)
            .and_then(|n| n.checked_add(WS_HEADER_LEN))
            .ok_or_else(|| PagerError::Protocol("working set payload size overflow".into()))?;
        if payload.len() != expected_len {
            return Err(PagerError::Protocol(format!(
                "working set payload length {} does not match expected {expected_len}",
                payload.len()
            )));
        }

        let mut entries = Vec::with_capacity(entry_count);
        let mut cursor = WS_HEADER_LEN;
        for _ in 0..entry_count {
            let ref_idx =
                u32::from_le_bytes(payload[cursor..cursor + 4].try_into().expect("4 bytes"))
                    as usize;
            let offset = u64::from_le_bytes(
                payload[cursor + 4..cursor + 12]
                    .try_into()
                    .expect("8 bytes"),
            );
            let len = u64::from_le_bytes(
                payload[cursor + 12..cursor + 20]
                    .try_into()
                    .expect("8 bytes"),
            );
            cursor += WS_ENTRY_LEN;

            let blob_id = *env.refs.get(ref_idx).ok_or_else(|| {
                PagerError::Protocol(format!(
                    "working set ref_idx {ref_idx} out of bounds (refs.len() == {})",
                    env.refs.len()
                ))
            })?;
            entries.push(PrefetchRange {
                blob_id,
                offset,
                len,
            });
        }

        Ok(Self { entries })
    }

    /// Encode directly into [`IndexEnvelope`] wire bytes.
    pub fn encode(&self) -> Result<Vec<u8>, PagerError> {
        Ok(self.to_envelope()?.encode()?)
    }

    /// Decode directly from [`IndexEnvelope`] wire bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, PagerError> {
        let env = IndexEnvelope::decode(bytes)?;
        Self::from_envelope(&env)
    }

    /// Store this working set as an [`IndexKind::WorkingSetList`] index blob in `store` (along
    /// with its verified [`LeafManifest`] sidecar if supported).
    pub fn store_to(&self, store: &dyn PagerBlobStore) -> Result<(BlobId, BlobMeta), PagerError> {
        let env = self.to_envelope()?;
        let bytes = env.encode()?;
        let (id, manifest) =
            LeafManifest::compute(rvisor_blob::BlobClass::Index, &bytes, DEFAULT_LEAF_SIZE)?;
        let meta = store.put(&id, &bytes)?;
        store.put_leaf_manifest_sidecar(&id, &manifest)?;
        Ok((id, meta))
    }

    /// Fetch, cryptographically verify, and decode a [`WorkingSetList`] index blob from `store`.
    pub fn load_from(store: &dyn BlobStore, id: &BlobId) -> Result<Self, PagerError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}

/// Summary returned when waiting on a background working-set prefetch handle.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PrefetchReport {
    pub requested: usize,
    pub succeeded: usize,
    pub failed: usize,
}

/// Handle to a background working-set prefetch task launched by [`apply_working_set_prefetch`].
pub struct PrefetchHandle {
    requested: usize,
    join: Option<JoinHandle<PrefetchReport>>,
}

impl PrefetchHandle {
    /// Number of ranges scheduled for prefetch.
    pub const fn requested(&self) -> usize {
        self.requested
    }

    /// Wait for the background prefetch to finish and return its [`PrefetchReport`].
    pub fn wait(mut self) -> PrefetchReport {
        match self.join.take() {
            Some(h) => h.join().unwrap_or(PrefetchReport {
                requested: self.requested,
                succeeded: 0,
                failed: self.requested,
            }),
            None => PrefetchReport::default(),
        }
    }
}

impl Drop for PrefetchHandle {
    fn drop(&mut self) {
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

/// Decode a [`WorkingSetList`] index blob (`ws_blob_id`) from `store` and start background
/// prefetch of all its ranges into `cache`.
pub fn apply_working_set_prefetch(
    cache: Arc<PagerCache>,
    store: &dyn BlobStore,
    ws_blob_id: &BlobId,
) -> Result<PrefetchHandle, PagerError> {
    let list = WorkingSetList::load_from(store, ws_blob_id)?;
    let requested = list.entries.len();
    let handle = thread::Builder::new()
        .name("pager-ws-prefetch".into())
        .spawn(move || {
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            for target in list.entries {
                match cache.prefetch_range(target.blob_id, target.offset, target.len) {
                    Ok(()) => succeeded += 1,
                    Err(_) => failed += 1,
                }
            }
            PrefetchReport {
                requested,
                succeeded,
                failed,
            }
        })?;
    Ok(PrefetchHandle {
        requested,
        join: Some(handle),
    })
}

struct PrefetchQueue {
    tasks: VecDeque<PrefetchRange>,
    in_flight: usize,
    shutdown: bool,
}

/// Bounded worker thread pool driving asynchronous `Prefetch` IPC requests into [`PagerCache`].
pub struct PrefetchPool {
    queue: Arc<(Mutex<PrefetchQueue>, Condvar)>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl PrefetchPool {
    /// Spawn `worker_count` background prefetch worker threads feeding `cache`.
    pub fn spawn(cache: Arc<PagerCache>, worker_count: usize) -> Result<Self, PagerError> {
        let count = worker_count.max(1);
        let queue = Arc::new((
            Mutex::new(PrefetchQueue {
                tasks: VecDeque::new(),
                in_flight: 0,
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            let q = Arc::clone(&queue);
            let c = Arc::clone(&cache);
            let handle = thread::Builder::new()
                .name(format!("pager-prefetch-{idx}"))
                .spawn(move || prefetch_worker_loop(q, c))?;
            workers.push(handle);
        }

        Ok(Self {
            queue,
            workers: Mutex::new(workers),
        })
    }

    /// Enqueue `targets` for asynchronous background prefetch (non-blocking).
    pub fn enqueue(&self, targets: Vec<PrefetchRange>) {
        if targets.is_empty() {
            return;
        }
        let (lock, cv) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return;
        }
        guard.tasks.extend(targets);
        cv.notify_all();
    }

    /// Block until all currently queued and in-flight prefetch tasks finish.
    pub fn wait_idle(&self) {
        let (lock, cv) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.tasks.is_empty() || guard.in_flight > 0 {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Stop all worker threads cleanly.
    pub fn shutdown(&self) {
        let (lock, cv) = &*self.queue;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.tasks.clear();
            cv.notify_all();
        }
        let handles = std::mem::take(&mut *self.workers.lock().unwrap_or_else(|e| e.into_inner()));
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for PrefetchPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn prefetch_worker_loop(queue: Arc<(Mutex<PrefetchQueue>, Condvar)>, cache: Arc<PagerCache>) {
    let (lock, cv) = &*queue;
    loop {
        let target = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if guard.shutdown {
                    return;
                }
                if let Some(t) = guard.tasks.pop_front() {
                    guard.in_flight += 1;
                    break t;
                }
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        let _ = cache.prefetch_range(target.blob_id, target.offset, target.len);

        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight -= 1;
        if guard.tasks.is_empty() && guard.in_flight == 0 {
            cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use rvisor_blob::{MemoryStore, hash_data};

    use super::*;

    #[test]
    fn working_set_recorder_preserves_first_touch_order_and_envelope_refs() {
        let b1 = hash_data(b"blob-1");
        let b2 = hash_data(b"blob-2");
        let b3 = hash_data(b"blob-3");

        let mut rec = WorkingSetRecorder::new();
        assert!(rec.record(b2, 4096, 4096));
        assert!(rec.record(b1, 0, 8192));
        assert!(!rec.record(b2, 4096, 4096)); // duplicate ignored
        assert!(rec.record(b2, 8192, 4096));
        assert!(rec.record(b3, 0, 1024));

        let list = rec.finish();
        assert_eq!(list.entries.len(), 4);
        assert_eq!(list.entries[0].blob_id, b2);
        assert_eq!(list.entries[1].blob_id, b1);
        assert_eq!(list.entries[2].blob_id, b2);
        assert_eq!(list.entries[3].blob_id, b3);

        let encoded = list.encode().unwrap();
        let (kind, parsed_refs) = IndexEnvelope::parse_refs(&encoded).unwrap();
        assert_eq!(kind, IndexKind::WorkingSetList);
        assert_eq!(parsed_refs, vec![b2, b1, b3]);

        let decoded = WorkingSetList::decode(&encoded).unwrap();
        assert_eq!(decoded, list);

        let store = MemoryStore::new();
        let (ws_id, _) = list.store_to(&store).unwrap();
        let loaded = WorkingSetList::load_from(&store, &ws_id).unwrap();
        assert_eq!(loaded, list);
    }
}
