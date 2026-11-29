//! Value blob-spilling (`rvisor-blob`), session management, ephemeral lifetimes, and catalog types.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rvisor_blob::{BlobId, BlobStore, BlobTag};

use crate::error::DataError;
use crate::proto::{BinReader, BinWriter, Consistency, ObjectKind};
use crate::util::FastBuildHasher;

/// Default threshold above which payload values transparently spill to `rvisor-blob` (64 KiB).
pub const DEFAULT_BLOB_SPILL_THRESHOLD: usize = 64 * 1024;

/// Default session TTL when client passes `ttl_ms == 0` (60 seconds).
pub const DEFAULT_SESSION_TTL_MS: u64 = 60_000;

/// Default standalone ephemeral object TTL when `session_id == 0` (5 minutes).
pub const DEFAULT_EPHEMERAL_TTL_MS: u64 = 300_000;

/// Stored byte payload that stays inline (or zero-copy shared slice) for small values and
/// transparently spills to content-addressed `rvisor-blob` storage for large values.
#[derive(Clone, Debug)]
pub enum StoredValue {
    /// Owned small inline bytes.
    Inline(Vec<u8>),
    /// Zero-copy slice into a shared frame batch buffer (eliminates per-item allocations on
    /// `RingAppend` / `QueuePut` hot paths).
    SharedSlice {
        buf: Arc<Vec<u8>>,
        start: u32,
        len: u32,
    },
    /// Large value spilled to `rvisor-blob` (`BlobId` + original byte length).
    Spilled { blob_id: BlobId, len: u32 },
}

impl StoredValue {
    #[inline]
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Inline(v) => v.len(),
            Self::SharedSlice { len, .. } => *len as usize,
            Self::Spilled { len, .. } => *len as usize,
        }
    }

    #[inline]
    pub fn is_spilled(&self) -> bool {
        matches!(self, Self::Spilled { .. })
    }

    #[inline]
    pub fn blob_id(&self) -> Option<BlobId> {
        match self {
            Self::Spilled { blob_id, .. } => Some(*blob_id),
            Self::Inline(_) | Self::SharedSlice { .. } => None,
        }
    }

    #[inline]
    pub fn as_inline_slice(&self) -> Option<&[u8]> {
        match self {
            Self::Inline(v) => Some(v.as_slice()),
            Self::SharedSlice { buf, start, len } => {
                let s = *start as usize;
                let e = s + (*len as usize);
                Some(&buf[s..e])
            }
            Self::Spilled { .. } => None,
        }
    }

    /// Detach a `SharedSlice` into an owned `Inline` buffer (e.g., on nack so a single redelivered
    /// item never pins an entire batch buffer in memory).
    pub fn detach_owned(&mut self) {
        if let Self::SharedSlice { buf, start, len } = self {
            let s = *start as usize;
            let e = s + (*len as usize);
            *self = Self::Inline(buf[s..e].to_vec());
        }
    }
}

/// Manages transparent large-value spilling into an `rvisor-blob` [`BlobStore`].
#[derive(Clone)]
pub struct BlobSpiller {
    store: Arc<dyn BlobStore>,
    threshold: usize,
}

impl std::fmt::Debug for BlobSpiller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobSpiller")
            .field("threshold", &self.threshold)
            .finish()
    }
}

impl BlobSpiller {
    pub fn new(store: Arc<dyn BlobStore>, threshold: usize) -> Self {
        Self { store, threshold }
    }

    #[inline]
    pub fn threshold(&self) -> usize {
        self.threshold
    }

    pub fn store(&self) -> &Arc<dyn BlobStore> {
        &self.store
    }

    /// Store an owned `Vec<u8>`, spilling to `rvisor-blob` if `data.len() > threshold`.
    #[inline]
    pub fn store_owned(&self, data: Vec<u8>) -> Result<StoredValue, DataError> {
        if data.len() > self.threshold {
            let len = u32::try_from(data.len()).map_err(|_| {
                DataError::InvalidArgument("payload exceeds u32 length limit".into())
            })?;
            let (blob_id, _) = self.store.put_data(&data)?;
            Ok(StoredValue::Spilled { blob_id, len })
        } else {
            Ok(StoredValue::Inline(data))
        }
    }

    /// Store a byte slice, spilling to `rvisor-blob` if `data.len() > threshold`.
    #[inline]
    pub fn store_slice(&self, data: &[u8]) -> Result<StoredValue, DataError> {
        if data.len() > self.threshold {
            let len = u32::try_from(data.len()).map_err(|_| {
                DataError::InvalidArgument("payload exceeds u32 length limit".into())
            })?;
            let (blob_id, _) = self.store.put_data(data)?;
            Ok(StoredValue::Spilled { blob_id, len })
        } else {
            Ok(StoredValue::Inline(data.to_vec()))
        }
    }

    /// Store a slice inside a shared frame buffer without copying unless it spills to `rvisor-blob`.
    #[inline]
    pub fn store_shared(
        &self,
        buf: &Arc<Vec<u8>>,
        start: u32,
        len: u32,
    ) -> Result<StoredValue, DataError> {
        let len_usize = len as usize;
        if len_usize > self.threshold {
            let s = start as usize;
            let (blob_id, _) = self.store.put_data(&buf[s..s + len_usize])?;
            Ok(StoredValue::Spilled { blob_id, len })
        } else {
            Ok(StoredValue::SharedSlice {
                buf: Arc::clone(buf),
                start,
                len,
            })
        }
    }

    /// Resolve a [`StoredValue`] into an owned `Vec<u8>`.
    #[inline]
    pub fn resolve_to_vec(&self, val: &StoredValue) -> Result<Vec<u8>, DataError> {
        match val {
            StoredValue::Inline(v) => Ok(v.clone()),
            StoredValue::SharedSlice { buf, start, len } => {
                let s = *start as usize;
                let e = s + (*len as usize);
                Ok(buf[s..e].to_vec())
            }
            StoredValue::Spilled { blob_id, .. } => Ok(self.store.get(blob_id)?),
        }
    }

    /// Write a [`StoredValue`] as a length-prefixed `bytes` field into `w` with zero extra
    /// allocation when inline or shared.
    #[inline]
    pub fn write_resolved_bytes(
        &self,
        val: &StoredValue,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        match val {
            StoredValue::Inline(v) => {
                w.write_bytes(v);
                Ok(())
            }
            StoredValue::SharedSlice { buf, start, len } => {
                let s = *start as usize;
                let e = s + (*len as usize);
                w.write_bytes(&buf[s..e]);
                Ok(())
            }
            StoredValue::Spilled { blob_id, .. } => {
                let bytes = self.store.get(blob_id)?;
                w.write_bytes(&bytes);
                Ok(())
            }
        }
    }

    /// Encode a [`StoredValue`] for WAL persistence (`inline_for_replication == true` forces raw
    /// bytes so followers with independent local blob stores stay self-contained).
    pub fn encode_wal_value(
        &self,
        val: &StoredValue,
        inline_for_replication: bool,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        if !inline_for_replication && let StoredValue::Spilled { blob_id, len } = val {
            w.write_u8(1);
            w.write_u8(blob_id.tag.0);
            w.write_raw(&blob_id.digest);
            w.write_u32(*len);
            return Ok(());
        }
        w.write_u8(0);
        self.write_resolved_bytes(val, w)
    }

    /// Decode a [`StoredValue`] written by [`Self::encode_wal_value`].
    pub fn decode_wal_value(&self, r: &mut BinReader<'_>) -> Result<StoredValue, DataError> {
        match r.read_u8()? {
            0 => {
                let bytes = r.read_bytes_slice()?;
                self.store_slice(bytes)
            }
            1 => {
                let tag = BlobTag(r.read_u8()?);
                let mut digest = [0u8; 32];
                for b in &mut digest {
                    *b = r.read_u8()?;
                }
                let len = r.read_u32()?;
                Ok(StoredValue::Spilled {
                    blob_id: BlobId::new(tag, digest),
                    len,
                })
            }
            other => Err(DataError::InvalidFrame(format!(
                "invalid WAL StoredValue tag {other}"
            ))),
        }
    }
}

/// Active client session owning ephemeral objects.
#[derive(Clone, Debug)]
pub struct SessionEntry {
    pub session_id: u64,
    pub label: String,
    pub ttl_ms: u64,
    pub expires_at_ms: u64,
    pub ephemeral_objects: HashSet<u64, FastBuildHasher>,
}

/// Tracks active sessions and their ephemeral object ownership.
#[derive(Debug)]
pub struct SessionTable {
    next_session_id: u64,
    sessions: HashMap<u64, SessionEntry, FastBuildHasher>,
}

impl Default for SessionTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionTable {
    pub fn new() -> Self {
        Self {
            next_session_id: 1,
            sessions: HashMap::with_hasher(FastBuildHasher::new()),
        }
    }

    pub fn open(&mut self, ttl_ms: u64, label: String, now_ms: u64) -> (u64, u64) {
        let (session_id, ttl_ms, expires_at_ms) = self.reserve(ttl_ms, now_ms);
        self.insert(session_id, ttl_ms, expires_at_ms, label);
        (session_id, expires_at_ms)
    }

    /// Allocate a session ID and its `(ttl_ms, expires_at_ms)` without opening it yet.
    pub fn reserve(&mut self, ttl_ms: u64, now_ms: u64) -> (u64, u64, u64) {
        let ttl_ms = if ttl_ms == 0 {
            DEFAULT_SESSION_TTL_MS
        } else {
            ttl_ms
        };
        let session_id = self.next_session_id;
        self.next_session_id += 1;
        (session_id, ttl_ms, now_ms.saturating_add(ttl_ms))
    }

    pub fn insert(&mut self, session_id: u64, ttl_ms: u64, expires_at_ms: u64, label: String) {
        self.next_session_id = self.next_session_id.max(session_id.saturating_add(1));
        self.sessions.insert(
            session_id,
            SessionEntry {
                session_id,
                label,
                ttl_ms,
                expires_at_ms,
                ephemeral_objects: HashSet::with_hasher(FastBuildHasher::new()),
            },
        );
    }

    pub fn heartbeat(
        &mut self,
        session_id: u64,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<u64, DataError> {
        let (ttl_ms, expires_at_ms) = self.renewal(session_id, ttl_ms, now_ms)?;
        Ok(self.set_expiry(session_id, ttl_ms, expires_at_ms))
    }

    /// The `(ttl_ms, expires_at_ms)` a heartbeat at `now_ms` would set, without setting it.
    pub fn renewal(
        &self,
        session_id: u64,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<(u64, u64), DataError> {
        let entry = self
            .sessions
            .get(&session_id)
            .ok_or_else(|| DataError::NotFound(format!("session {session_id} not found")))?;
        if entry.expires_at_ms <= now_ms {
            return Err(DataError::NotFound(format!(
                "session {session_id} has expired"
            )));
        }
        let ttl_ms = if ttl_ms == 0 { entry.ttl_ms } else { ttl_ms };
        Ok((ttl_ms, now_ms.saturating_add(ttl_ms)))
    }

    /// Extend a session's expiry and return the resulting one (`0` if the session is gone). A
    /// heartbeat applied out of order never shortens it.
    pub fn set_expiry(&mut self, session_id: u64, ttl_ms: u64, expires_at_ms: u64) -> u64 {
        let Some(entry) = self.sessions.get_mut(&session_id) else {
            return 0;
        };
        if expires_at_ms >= entry.expires_at_ms {
            entry.ttl_ms = ttl_ms;
            entry.expires_at_ms = expires_at_ms;
        }
        entry.expires_at_ms
    }

    pub fn contains(&self, session_id: u64) -> bool {
        self.sessions.contains_key(&session_id)
    }

    pub fn next_session_id(&self) -> u64 {
        self.next_session_id
    }

    pub fn raise_next_session_id(&mut self, next: u64) {
        self.next_session_id = self.next_session_id.max(next);
    }

    /// All sessions in ascending ID order.
    pub fn entries(&self) -> Vec<&SessionEntry> {
        let mut v: Vec<&SessionEntry> = self.sessions.values().collect();
        v.sort_unstable_by_key(|s| s.session_id);
        v
    }

    pub fn close(&mut self, session_id: u64) -> Vec<u64> {
        match self.sessions.remove(&session_id) {
            Some(entry) => entry.ephemeral_objects.into_iter().collect(),
            None => Vec::new(),
        }
    }

    pub fn attach_ephemeral(
        &mut self,
        session_id: u64,
        object_id: u64,
        now_ms: u64,
    ) -> Result<(), DataError> {
        let entry = self
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| DataError::NotFound(format!("session {session_id} not found")))?;
        if entry.expires_at_ms <= now_ms {
            return Err(DataError::NotFound(format!(
                "session {session_id} has expired"
            )));
        }
        entry.ephemeral_objects.insert(object_id);
        Ok(())
    }

    pub fn detach_ephemeral(&mut self, session_id: u64, object_id: u64) {
        if let Some(entry) = self.sessions.get_mut(&session_id) {
            entry.ephemeral_objects.remove(&object_id);
        }
    }

    /// IDs of all sessions whose `expires_at_ms <= now_ms`.
    pub fn expired_ids(&self, now_ms: u64) -> Vec<u64> {
        self.sessions
            .iter()
            .filter(|(_, s)| s.expires_at_ms <= now_ms)
            .map(|(&id, _)| id)
            .collect()
    }
}

/// Immutable descriptor for an object in the service catalog.
#[derive(Clone, Debug)]
pub struct ObjectMeta {
    pub object_id: u64,
    pub kind: ObjectKind,
    pub namespace: String,
    pub name: String,
    pub ephemeral: bool,
    pub session_id: u64,
    pub standalone_expires_at_ms: Option<u64>,
    pub consistency: Consistency,
    pub durable_default: bool,
    pub home_region: String,
    pub remote_object_id: Option<u64>,
}
