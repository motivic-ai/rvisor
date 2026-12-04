//! Value blob-spilling (`rvisor-blob`), session management, ephemeral lifetimes, and catalog types.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use rvisor_blob::{BlobId, BlobStore, BlobTag};
use rvisor_protocol::JobId;

use crate::error::DataError;
use crate::proto::{BinReader, BinWriter, Consistency, ObjectKind};
use crate::util::FastBuildHasher;

/// Default threshold above which payload values transparently spill to `rvisor-blob` (64 KiB).
pub const DEFAULT_BLOB_SPILL_THRESHOLD: usize = 64 * 1024;

/// Default session TTL when client passes `ttl_ms == 0` (60 seconds).
pub const DEFAULT_SESSION_TTL_MS: u64 = 60_000;

/// Default standalone ephemeral object TTL when `session_id == 0` (5 minutes).
pub const DEFAULT_EPHEMERAL_TTL_MS: u64 = 300_000;

/// Maximum number of revoked session IDs retained for explicit `FencingTokenStale` diagnostics.
/// Older revoked IDs are evicted FIFO and still fail closed with `NotFound`.
pub const MAX_REVOKED_SESSIONS: usize = 16_384;

/// Stored byte payload that stays inline (or zero-copy shared slice) for small values and
/// transparently spills to content-addressed `rvisor-blob` storage for large values.
///
/// `Clone` is O(1) (`Arc::clone` / `Copy`) for every variant with zero bulk payload copying,
/// enabling point-in-time frozen snapshots off the Raft actor thread.
#[derive(Clone, Debug)]
pub enum StoredValue {
    /// Reference-counted inline bytes (`Clone` is O(1)).
    Inline(Arc<[u8]>),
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
    /// Construct an inline [`StoredValue`] from a borrowed byte slice.
    #[inline]
    pub fn from_slice(data: &[u8]) -> Self {
        Self::Inline(Arc::from(data))
    }

    /// Construct a [`StoredValue`] from an owned `Vec<u8>` without copying the underlying buffer
    /// when `data.len() <= u32::MAX`.
    #[inline]
    pub fn from_owned(data: Vec<u8>) -> Self {
        match u32::try_from(data.len()) {
            Ok(len) => Self::SharedSlice {
                buf: Arc::new(data),
                start: 0,
                len,
            },
            Err(_) => Self::Inline(Arc::from(data)),
        }
    }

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
            Self::Inline(v) => Some(v.as_ref()),
            Self::SharedSlice { buf, start, len } => {
                let s = *start as usize;
                let e = s + (*len as usize);
                Some(&buf[s..e])
            }
            Self::Spilled { .. } => None,
        }
    }

    /// Detach a `SharedSlice` into a standalone `Inline` buffer when it slices a sub-range of a
    /// larger batch buffer (e.g., on nack so a single redelivered item never pins an entire batch
    /// buffer in memory).
    pub fn detach_owned(&mut self) {
        if let Self::SharedSlice { buf, start, len } = self {
            let s = *start as usize;
            let e = s + (*len as usize);
            if s > 0 || e < buf.len() {
                *self = Self::Inline(Arc::from(&buf[s..e]));
            }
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
            Ok(StoredValue::from_owned(data))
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
            Ok(StoredValue::from_slice(data))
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
            StoredValue::Inline(v) => Ok(v.to_vec()),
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

    /// Write the leading `min(preview_bytes, val.byte_len())` bytes of `val` as a length-prefixed
    /// `bytes` field into `w`. For spilled values, reads only that prefix range via
    /// [`BlobStore::get_range`], never the full blob.
    #[inline]
    pub fn write_preview_bytes(
        &self,
        val: &StoredValue,
        preview_bytes: usize,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        let take = preview_bytes.min(val.byte_len());
        if take == 0 {
            w.write_bytes(&[]);
            return Ok(());
        }
        match val {
            StoredValue::Inline(v) => {
                w.write_bytes(&v[..take]);
                Ok(())
            }
            StoredValue::SharedSlice { buf, start, .. } => {
                let s = *start as usize;
                w.write_bytes(&buf[s..s + take]);
                Ok(())
            }
            StoredValue::Spilled { blob_id, .. } => {
                let bytes = self.store.get_range(blob_id, 0, take)?;
                if bytes.len() != take {
                    return Err(DataError::InternalError(format!(
                        "blob store short range read: expected {take} bytes, got {}",
                        bytes.len()
                    )));
                }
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
        let parsed = ParsedWalValue::decode(r)?;
        self.materialize_wal_value(parsed)
    }

    /// Materialize a previously validated [`ParsedWalValue`] into a [`StoredValue`], spilling
    /// inline payloads above `self.threshold` to the blob store.
    #[inline]
    pub fn materialize_wal_value(&self, val: ParsedWalValue<'_>) -> Result<StoredValue, DataError> {
        match val {
            ParsedWalValue::Inline(bytes) => self.store_slice(bytes),
            ParsedWalValue::Spilled { blob_id, len } => Ok(StoredValue::Spilled { blob_id, len }),
        }
    }
}

/// Borrowed, syntax-validated representation of a WAL-encoded [`StoredValue`].
///
/// Decoded via [`ParsedWalValue::decode`] without touching the blob store so WAL decoders can
/// validate the entire enclosing record (every field, tag, count, and trailing-bytes check)
/// before spilling any inline value via [`BlobSpiller::materialize_wal_value`].
#[derive(Clone, Copy, Debug)]
pub enum ParsedWalValue<'a> {
    Inline(&'a [u8]),
    Spilled { blob_id: BlobId, len: u32 },
}

impl<'a> ParsedWalValue<'a> {
    /// Parse and validate a WAL-encoded [`StoredValue`] without writing to any blob store.
    #[inline]
    pub fn decode(r: &mut BinReader<'a>) -> Result<Self, DataError> {
        match r.read_u8()? {
            0 => Ok(Self::Inline(r.read_bytes_slice()?)),
            1 => {
                let tag = BlobTag(r.read_u8()?);
                tag.algorithm().map_err(|err| {
                    DataError::InvalidFrame(format!(
                        "invalid WAL StoredValue blob tag {}: {err}",
                        tag.0
                    ))
                })?;
                let mut digest = [0u8; 32];
                for b in &mut digest {
                    *b = r.read_u8()?;
                }
                let len = r.read_u32()?;
                Ok(Self::Spilled {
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

/// Canonical lock `holder_id` bound to a session (`"session:<session_id>"`).
///
/// Locks acquired with a `holder_id` of `"session:<session_id>"` (or starting with
/// `"session:<session_id>:"`) are owned by that session:
/// - `LockAcquire` / `LockRenew` validate that the owning session is still active (rejecting
///   revoked/superseded sessions with [`DataError::FencingTokenStale`] and closed/expired
///   sessions with [`DataError::NotFound`]).
/// - When the session is closed, expires, or is revoked by a higher `placement_epoch` via
///   `SessionOpenFenced`, all locks held by that session are immediately released in
///   `LeaseEngine` while preserving strict fencing-token monotonicity.
pub fn session_holder_id(session_id: u64) -> String {
    format!("session:{session_id}")
}

/// Extract the owning `session_id` from a session-bound lock `holder_id`
/// (`"session:<id>"` or `"session:<id>:<suffix>"`).
pub fn parse_session_holder_id(holder_id: &str) -> Option<u64> {
    let rest = holder_id.strip_prefix("session:")?;
    let id_part = rest.split(':').next()?;
    if id_part.is_empty() {
        return None;
    }
    id_part.parse::<u64>().ok()
}

/// What fences a job's superseded placements, compared as `(incarnation, epoch)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobFence {
    pub incarnation: u64,
    pub epoch: u64,
}

impl std::fmt::Display for JobFence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "incarnation {} placement_epoch {}",
            self.incarnation, self.epoch
        )
    }
}

/// Active client session owning ephemeral objects and session-bound locks.
#[derive(Clone, Debug)]
pub struct SessionEntry {
    pub session_id: u64,
    pub label: String,
    pub ttl_ms: u64,
    pub expires_at_ms: u64,
    pub ephemeral_objects: HashSet<u64, FastBuildHasher>,
    /// The job and fence of a session opened via `SessionOpenFenced`.
    pub fencing: Option<(JobId, JobFence)>,
    /// Active session-bound locks held by this session: `(object_id, holder_id) -> fencing_token`.
    pub held_locks: HashMap<(u64, String), u64>,
}

/// Ephemeral objects (as `(owner_session_id, object_id)`) and held locks
/// (`(object_id, holder_id, fencing_token)`) owned by revoked sessions.
pub(crate) struct RevokedSessions {
    pub(crate) ephemeral_oids: Vec<(u64, u64)>,
    pub(crate) held_locks: Vec<(u64, String, u64)>,
}

/// Tracks active sessions, their ephemeral object and lock ownership, and monotonic per-job
/// placement epochs for split-brain fencing.
#[derive(Debug)]
pub struct SessionTable {
    next_session_id: u64,
    /// Exclusive upper bound of session IDs durably covered by a committed
    /// `WAL_CMD_SESSION_ID_FLOOR` record in this boot (local WAL only; `0` until reserved).
    local_id_ceiling: u64,
    sessions: HashMap<u64, SessionEntry, FastBuildHasher>,
    highest_fence: HashMap<JobId, (JobFence, u64), FastBuildHasher>,
    /// Local serving floor raised by a timed-out fence proposal whose commit outcome is unknown.
    /// Never encoded in snapshots; cleared once a committed raise reaches it or on snapshot restore.
    unconfirmed_fence: HashMap<JobId, JobFence, FastBuildHasher>,
    /// Session IDs explicitly revoked by a higher `placement_epoch` for the same `JobId`,
    /// bounded at [`MAX_REVOKED_SESSIONS`] via FIFO eviction in `revoked_sessions_order`.
    revoked_sessions: HashSet<u64, FastBuildHasher>,
    revoked_sessions_order: VecDeque<u64>,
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
            local_id_ceiling: 0,
            sessions: HashMap::with_hasher(FastBuildHasher::new()),
            highest_fence: HashMap::with_hasher(FastBuildHasher::new()),
            unconfirmed_fence: HashMap::with_hasher(FastBuildHasher::new()),
            revoked_sessions: HashSet::with_hasher(FastBuildHasher::new()),
            revoked_sessions_order: VecDeque::new(),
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
                fencing: None,
                held_locks: HashMap::new(),
            },
        );
    }

    /// Insert a session bound to `job_id` at `fence` and raise the job's fence to it.
    pub fn insert_fenced(
        &mut self,
        session_id: u64,
        ttl_ms: u64,
        expires_at_ms: u64,
        job_id: JobId,
        fence: JobFence,
    ) {
        self.next_session_id = self.next_session_id.max(session_id.saturating_add(1));
        self.raise_fence(job_id, fence, 0);
        let label = format!("{job_id}:epoch:{}", fence.epoch);
        self.sessions.insert(
            session_id,
            SessionEntry {
                session_id,
                label,
                ttl_ms,
                expires_at_ms,
                ephemeral_objects: HashSet::with_hasher(FastBuildHasher::new()),
                fencing: Some((job_id, fence)),
                held_locks: HashMap::new(),
            },
        );
    }

    /// Set the fencing binding on an already-inserted session (used during snapshot restore).
    pub fn set_session_fencing(&mut self, session_id: u64, job_id: JobId, fence: JobFence) {
        if let Some(entry) = self.sessions.get_mut(&session_id) {
            entry.fencing = Some((job_id, fence));
        }
    }

    /// The highest serving fence for `job_id`, including any unconfirmed local raise.
    pub fn highest_fence(&self, job_id: JobId) -> Option<JobFence> {
        match (
            self.highest_fence.get(&job_id).map(|(f, _)| *f),
            self.unconfirmed_fence.get(&job_id).copied(),
        ) {
            (Some(c), Some(u)) => Some(c.max(u)),
            (Some(c), None) => Some(c),
            (None, Some(u)) => Some(u),
            (None, None) => None,
        }
    }

    /// The highest committed fence recorded for `job_id`, excluding unconfirmed local raises.
    pub fn committed_fence(&self, job_id: JobId) -> Option<JobFence> {
        self.highest_fence.get(&job_id).map(|(f, _)| *f)
    }

    /// Log index of the record that last raised `job_id`'s committed fence on this member, or 0
    /// when restored from a snapshot (which leaves nothing ordered before it unapplied).
    pub fn fence_raised_at(&self, job_id: JobId) -> u64 {
        self.highest_fence.get(&job_id).map_or(0, |(_, idx)| *idx)
    }

    /// Raise `job_id`'s committed fence to `fence` if that is above it, clearing any unconfirmed
    /// local floor at or below `fence`. Returns `true` when the fence moved.
    pub fn raise_fence(&mut self, job_id: JobId, fence: JobFence, raised_at: u64) -> bool {
        let serving_moved = self.highest_fence(job_id).is_none_or(|cur| fence > cur);
        let committed_moved = match self.highest_fence.get_mut(&job_id) {
            Some((cur, cur_raised_at)) if fence > *cur => {
                *cur = fence;
                *cur_raised_at = (*cur_raised_at).max(raised_at);
                true
            }
            Some(_) => false,
            None => {
                self.highest_fence.insert(job_id, (fence, raised_at));
                true
            }
        };
        if self
            .unconfirmed_fence
            .get(&job_id)
            .is_some_and(|&u| fence >= u)
        {
            self.unconfirmed_fence.remove(&job_id);
        }
        serving_moved || committed_moved
    }

    /// Raise `job_id`'s local serving fence without marking it committed, after an ambiguous
    /// fence-raise append error (`Timeout`). Returns `true` when the serving fence moved.
    pub fn raise_fence_unconfirmed(&mut self, job_id: JobId, fence: JobFence) -> bool {
        if self.highest_fence(job_id).is_none_or(|cur| fence > cur) {
            self.unconfirmed_fence.insert(job_id, fence);
            true
        } else {
            false
        }
    }

    /// Every job's fence, sorted by `JobId`.
    pub fn highest_fences(&self) -> Vec<(JobId, JobFence)> {
        let mut out: Vec<(JobId, JobFence)> = self
            .highest_fence
            .iter()
            .map(|(&j, &(f, _))| (j, f))
            .collect();
        out.sort_unstable_by_key(|(j, _)| (j.shard, j.sequence));
        out
    }

    /// Returns `true` if `session_id` was explicitly revoked by a higher placement epoch.
    pub fn is_revoked(&self, session_id: u64) -> bool {
        self.revoked_sessions.contains(&session_id)
    }

    fn record_revoked_session(&mut self, sid: u64) {
        if self.revoked_sessions.insert(sid) {
            self.revoked_sessions_order.push_back(sid);
            while self.revoked_sessions_order.len() > MAX_REVOKED_SESSIONS {
                if let Some(evicted) = self.revoked_sessions_order.pop_front() {
                    self.revoked_sessions.remove(&evicted);
                }
            }
        }
    }

    /// Ephemeral object IDs currently owned by sessions of `job_id` whose fence is below `new_fence`.
    pub fn superseded_ephemeral_objects(&self, job_id: JobId, new_fence: JobFence) -> Vec<u64> {
        let mut oids = Vec::new();
        for entry in self.sessions.values() {
            if matches!(entry.fencing, Some((j, fence)) if j == job_id && fence < new_fence) {
                oids.extend(entry.ephemeral_objects.iter().copied());
            }
        }
        oids
    }

    /// Revoke all active sessions owned by `job_id` whose fence is below `new_fence`.
    ///
    /// Returns `(ephemeral_object_ids, held_locks)` where each held lock is
    /// `(object_id, holder_id, fencing_token)`.
    pub fn revoke_superseded_sessions(
        &mut self,
        job_id: JobId,
        new_fence: JobFence,
    ) -> (Vec<u64>, Vec<(u64, String, u64)>) {
        let revoked = self.revoke_superseded_sessions_owned(job_id, new_fence);
        let ephemeral_oids = revoked
            .ephemeral_oids
            .into_iter()
            .map(|(_, oid)| oid)
            .collect();
        (ephemeral_oids, revoked.held_locks)
    }

    /// Same as [`Self::revoke_superseded_sessions`], pairing each revoked ephemeral object ID
    /// with its owning session ID so callers can verify catalog ownership before unlinking.
    pub(crate) fn revoke_superseded_sessions_owned(
        &mut self,
        job_id: JobId,
        new_fence: JobFence,
    ) -> RevokedSessions {
        let mut to_revoke: Vec<u64> = self
            .sessions
            .iter()
            .filter_map(|(&sid, entry)| match entry.fencing {
                Some((j, fence)) if j == job_id && fence < new_fence => Some(sid),
                _ => None,
            })
            .collect();
        to_revoke.sort_unstable();

        let mut ephemeral_oids = Vec::new();
        let mut held_locks = Vec::new();
        for sid in to_revoke {
            self.record_revoked_session(sid);
            if let Some(entry) = self.sessions.remove(&sid) {
                ephemeral_oids.extend(entry.ephemeral_objects.into_iter().map(|oid| (sid, oid)));
                for ((oid, holder_id), token) in entry.held_locks {
                    held_locks.push((oid, holder_id, token));
                }
            }
        }
        RevokedSessions {
            ephemeral_oids,
            held_locks,
        }
    }

    /// Validate that `session_id` is currently active, not revoked, not expired, and not
    /// superseded by a higher placement epoch.
    pub fn validate_active_session(&self, session_id: u64, now_ms: u64) -> Result<(), DataError> {
        if self.revoked_sessions.contains(&session_id) {
            return Err(DataError::FencingTokenStale(format!(
                "session {session_id} was revoked by a higher placement epoch"
            )));
        }
        let entry = self
            .sessions
            .get(&session_id)
            .ok_or_else(|| DataError::NotFound(format!("session {session_id} not found")))?;
        if let Some((job_id, fence)) = entry.fencing
            && let Some(highest) = self.highest_fence(job_id)
            && fence < highest
        {
            return Err(DataError::FencingTokenStale(format!(
                "session {session_id} {fence} < active {highest}"
            )));
        }
        if entry.expires_at_ms <= now_ms {
            return Err(DataError::NotFound(format!(
                "session {session_id} has expired"
            )));
        }
        Ok(())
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
        self.validate_active_session(session_id, now_ms)?;
        let entry = self
            .sessions
            .get(&session_id)
            .expect("validated session exists");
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

    pub(crate) fn get(&self, session_id: u64) -> Option<&SessionEntry> {
        self.sessions.get(&session_id)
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

    pub fn local_id_ceiling(&self) -> u64 {
        self.local_id_ceiling
    }

    pub fn raise_local_id_ceiling(&mut self, ceiling: u64) {
        self.local_id_ceiling = self.local_id_ceiling.max(ceiling);
    }

    /// All sessions in ascending ID order.
    pub fn entries(&self) -> Vec<&SessionEntry> {
        let mut v: Vec<&SessionEntry> = self.sessions.values().collect();
        v.sort_unstable_by_key(|s| s.session_id);
        v
    }

    pub fn close(&mut self, session_id: u64) -> Vec<u64> {
        self.close_with_locks(session_id).0
    }

    /// Close `session_id` and return `(ephemeral_object_ids, held_locks)`.
    pub fn close_with_locks(&mut self, session_id: u64) -> (Vec<u64>, Vec<(u64, String, u64)>) {
        match self.sessions.remove(&session_id) {
            Some(entry) => {
                let oids = entry.ephemeral_objects.into_iter().collect();
                let locks = entry
                    .held_locks
                    .into_iter()
                    .map(|((oid, holder_id), token)| (oid, holder_id, token))
                    .collect();
                (oids, locks)
            }
            None => (Vec::new(), Vec::new()),
        }
    }

    pub fn attach_ephemeral(
        &mut self,
        session_id: u64,
        object_id: u64,
        now_ms: u64,
    ) -> Result<(), DataError> {
        if self.revoked_sessions.contains(&session_id) {
            return Err(DataError::FencingTokenStale(format!(
                "session {session_id} was revoked by a higher placement epoch"
            )));
        }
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

    /// Record a session-bound lock grant so it is automatically released if the session closes,
    /// expires, or is revoked by a higher placement epoch.
    pub fn attach_lock(
        &mut self,
        session_id: u64,
        object_id: u64,
        holder_id: String,
        fencing_token: u64,
    ) -> Result<(), DataError> {
        if self.revoked_sessions.contains(&session_id) {
            return Err(DataError::FencingTokenStale(format!(
                "session {session_id} was revoked by a higher placement epoch"
            )));
        }
        let entry = self
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| DataError::NotFound(format!("session {session_id} not found")))?;
        entry
            .held_locks
            .insert((object_id, holder_id), fencing_token);
        Ok(())
    }

    /// Remove a session-bound lock record after full release.
    pub fn detach_lock(&mut self, session_id: u64, object_id: u64, holder_id: &str) {
        if let Some(entry) = self.sessions.get_mut(&session_id) {
            entry.held_locks.remove(&(object_id, holder_id.to_owned()));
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
    pub reserved_namespace: bool,
    pub name: String,
    pub ephemeral: bool,
    pub session_id: u64,
    pub standalone_expires_at_ms: Option<u64>,
    pub consistency: Consistency,
    pub durable_default: bool,
    pub home_region: String,
    pub remote_object_id: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fenced_session_is_labelled_with_its_job_id_text_and_epoch() {
        let mut table = SessionTable::new();
        let (sid, ttl_ms, exp) = table.reserve(60_000, 1_000);
        table.insert_fenced(sid, ttl_ms, exp, JobId::new(1, 7), at_epoch(3));
        assert_eq!(table.sessions[&sid].label, "job-000g000000000007:epoch:3");
    }

    fn at_epoch(epoch: u64) -> JobFence {
        JobFence {
            incarnation: 1,
            epoch,
        }
    }

    #[test]
    fn a_fence_rises_by_incarnation_first_and_never_falls() {
        let mut table = SessionTable::new();
        let job = JobId::new(1, 7);
        assert!(table.raise_fence(job, at_epoch(9), 12));
        assert!(!table.raise_fence(job, at_epoch(9), 15));
        assert!(!table.raise_fence(job, at_epoch(8), 20));
        assert_eq!(table.fence_raised_at(job), 12);
        let next = JobFence {
            incarnation: 2,
            epoch: 1,
        };
        assert!(table.raise_fence(job, next, 25));
        assert!(!table.raise_fence(job, at_epoch(10), 30));
        assert_eq!(table.fence_raised_at(job), 25);
        assert_eq!(table.highest_fence(job), Some(next));
        assert_eq!(table.highest_fence(JobId::new(1, 8)), None);
    }

    #[test]
    fn revoked_sessions_table_is_fifo_bounded_and_evicted_entries_fail_closed() {
        let mut table = SessionTable::new();
        let job = JobId::new(1, 7);
        let overflow = 64usize;
        let total = MAX_REVOKED_SESSIONS + overflow;
        let now_ms = 1_000;

        let mut revoked_ids = Vec::with_capacity(total);
        for i in 0..total {
            let epoch = (i as u64) + 1;
            let (sid, ttl_ms, exp) = table.reserve(60_000, now_ms);
            table.insert_fenced(sid, ttl_ms, exp, job, at_epoch(epoch));
            let _ = table.revoke_superseded_sessions(job, at_epoch(epoch + 1));
            revoked_ids.push(sid);
        }

        assert_eq!(table.revoked_sessions.len(), MAX_REVOKED_SESSIONS);
        assert_eq!(table.revoked_sessions_order.len(), MAX_REVOKED_SESSIONS);

        // Oldest `overflow` revoked sessions were evicted FIFO and still fail closed with NotFound.
        for &evicted_sid in &revoked_ids[..overflow] {
            assert!(!table.is_revoked(evicted_sid));
            assert!(matches!(
                table.validate_active_session(evicted_sid, now_ms),
                Err(DataError::NotFound(_))
            ));
            assert!(matches!(
                table.attach_ephemeral(evicted_sid, 999, now_ms),
                Err(DataError::NotFound(_))
            ));
        }

        // Most recent `MAX_REVOKED_SESSIONS` revoked sessions remain tracked as FencingTokenStale.
        for &retained_sid in &[
            revoked_ids[overflow],
            revoked_ids[total / 2],
            revoked_ids[total - 1],
        ] {
            assert!(table.is_revoked(retained_sid));
            assert!(matches!(
                table.validate_active_session(retained_sid, now_ms),
                Err(DataError::FencingTokenStale(_))
            ));
            assert!(matches!(
                table.attach_ephemeral(retained_sid, 999, now_ms),
                Err(DataError::FencingTokenStale(_))
            ));
        }
    }
}
