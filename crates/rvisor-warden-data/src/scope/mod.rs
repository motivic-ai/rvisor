//! Per-sandbox `RVDT` v2 request/response filter for [`super::DataFile`].
//!
//! Enforces namespace pinning, a guest opcode allowlist, and per-sandbox `object_id` /
//! `session_id` isolation before bytes ever reach the upstream `rvisor-infra-data` socket.
//!
//! Memory is bounded per connection: headers and 8-byte id prefixes are inspected in small
//! fixed buffers, `CreateOrOpenObject` payloads are capped at [`MAX_CREATE_PAYLOAD`], and
//! validated data payloads stream straight through without full-frame buffering.

mod conn_filter;
mod rx;
#[cfg(test)]
mod tests;
mod upstream;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_RESPONSE, FLAG_STREAM_END, FRAME_HEADER_LEN,
    OP_CANCEL_STREAM, OP_CLOSE_SESSION, OP_COUNTER_ADD, OP_COUNTER_CAS, OP_CREATE_OR_OPEN,
    OP_DICT_GET, OP_DICT_SCAN, OP_FUTURE_ACK_NOTIFICATION, OP_FUTURE_RESOLVE, OP_HEARTBEAT_SESSION,
    OP_HELLO, OP_LOCK_ACQUIRE, OP_LOCK_CHECK, OP_LOCK_RELEASE, OP_LOCK_RENEW, OP_OPEN_OBJECT,
    OP_OPEN_SESSION, OP_PING, OP_QUEUE_NACK, OP_QUEUE_PEEK, OP_QUEUE_PUT, OP_QUEUE_STATS,
    OP_RING_APPEND, OP_RING_STATS,
};

use super::guardian::{DEFAULT_SAFETY_MARGIN, LeaseGuardian};

pub(crate) use conn_filter::{ConnFilter, read_and_observe};
pub(crate) use upstream::UpstreamFrameFilter;

/// Maximum `CreateOrOpenObject` payload buffered for inspection.
pub(super) const MAX_CREATE_PAYLOAD: usize = 64 * 1024;
/// Maximum `LockAcquire` / `LockRelease` / `LockRenew` payload buffered when a guardian is attached.
pub(super) const MAX_LOCK_PAYLOAD: usize = 64 * 1024;
/// Minimum valid `CreateOrOpenObject` prefix (`kind: u8` + `ns_len: u32` + `name_len: u32` + `session_id: u64`).
pub(super) const MIN_CREATE_PAYLOAD: usize = 1 + 4 + 4 + 8;
/// Minimum valid `OpenObject` payload (`ns_len: u32` + `name_len: u32` + `kind: u8`).
pub(super) const MIN_OPEN_PAYLOAD: usize = 4 + 4 + 1;
/// Response prefix length (`object_id: u64` + `created: u8` + `kind: u8`) needed to capture the
/// resolved object kind from an `OpenObject` (`kind == 0`) reply.
pub(super) const OPEN_OBJECT_RESP_KIND_LEN: usize = 10;
/// Minimum valid `LockAcquire` payload (`object_id: u64` + `holder_len: u32` + `mode: u8` + `ttl_ms: u64` + `wait_ms: u32`).
pub(super) const MIN_LOCK_ACQUIRE_PAYLOAD: usize = 8 + 4 + 1 + 8 + 4;
/// Minimum valid `LockRelease` payload (`object_id: u64` + `holder_len: u32` + `fencing_token: u64`).
pub(super) const MIN_LOCK_RELEASE_PAYLOAD: usize = 8 + 4 + 8;
/// Minimum valid `LockRenew` payload (`object_id: u64` + `holder_len: u32` + `fencing_token: u64` + `ttl_ms: u64`).
pub(super) const MIN_LOCK_RENEW_PAYLOAD: usize = 8 + 4 + 8 + 8;
/// Fixed `Ok` response payload sizes for lock opcodes.
pub(super) const LOCK_ACQUIRE_RESP_LEN: usize = 20;
pub(super) const LOCK_RENEW_RESP_LEN: usize = 16;
pub(super) const LOCK_RELEASE_RESP_LEN: usize = 4;
/// Maximum response prefix bytes captured by [`rx::RxTracker`].
pub(super) const MAX_CAPTURE_BYTES: usize = LOCK_ACQUIRE_RESP_LEN;
/// Maximum `object_id`s or `session_id`s tracked per sandbox scope.
pub(super) const MAX_TRACKED_IDS: usize = 65_536;
/// Maximum in-flight `CreateOrOpenObject`, `OpenSession`, or tracked lock stream IDs per connection.
pub(super) const MAX_PENDING_CAPTURES: usize = 1024;
/// Maximum queued local error replies per connection before backpressure (`EAGAIN`).
pub(super) const MAX_LOCAL_REPLY_BYTES: usize = 64 * 1024;

pub(super) const OBJECT_KIND_LOCK: u8 = 5;
pub(super) const OBJECT_KIND_RLOCK: u8 = 6;
pub(super) const OBJECT_KIND_RWLOCK: u8 = 7;

pub(super) const LOCK_MODE_REENTRANT: u8 = 2;
pub(super) const LOCK_MODE_SHARED: u8 = 3;

/// Per-sandbox isolation policy for [`super::DataFile`].
///
/// When configured on a [`super::DataFile`], only guest-permitted `RVDT` v2 opcodes pass to the
/// upstream socket:
/// - `CreateOrOpenObject` must name [`Self::namespace`] exactly and use `session_id == 0` or a
///   session opened by this sandbox.
/// - `OpenObject` must name [`Self::namespace`] exactly and only resolves existing objects in that
///   namespace.
/// - `HeartbeatSession` / `CloseSession` require a session opened by this sandbox.
/// - Ring, Queue, Dict, Counter, Lock, and Future operations require an `object_id` opened in
///   [`Self::namespace`] or pre-authorized in [`Self::allowed_objects`].
/// - Admin/replication opcodes (`DeleteObject`, `ListObjects`, `BlobRoots`, `0x07xx` sync) and
///   unknown opcodes are rejected locally with `StatusCode::Unauthorized` and never reach the
///   upstream server.
#[derive(Clone, Debug)]
pub struct DataScope {
    /// Exact namespace this sandbox is pinned to.
    pub namespace: String,
    /// Pre-authorized `object_id`s (e.g., a Function pool queue or handed-off Future).
    pub allowed_objects: Vec<u64>,
    /// Optional [`LeaseGuardian`] that automatically tracks guest `Lock`/`RLock`/`RWLock`
    /// leases acquired, renewed, and released through this scoped `/run/rvisor/data` file.
    pub guardian: Option<Arc<LeaseGuardian>>,
    /// Safety lead time before each lease's monotonic deadline at which [`LeaseGuardian`]
    /// triggers the guest expiry stop. Defaults to [`DEFAULT_SAFETY_MARGIN`].
    pub guardian_safety_margin: Duration,
}

impl DataScope {
    /// Create a scope pinned to `namespace` with no pre-authorized objects and no lease guardian.
    pub fn new(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            allowed_objects: Vec::new(),
            guardian: None,
            guardian_safety_margin: DEFAULT_SAFETY_MARGIN,
        }
    }

    /// Pre-authorize a single `object_id` for this sandbox.
    pub fn with_allowed_object(mut self, object_id: u64) -> Self {
        self.allowed_objects.push(object_id);
        self
    }

    /// Pre-authorize multiple `object_id`s for this sandbox.
    pub fn with_allowed_objects(mut self, ids: impl IntoIterator<Item = u64>) -> Self {
        self.allowed_objects.extend(ids);
        self
    }

    /// Attach a [`LeaseGuardian`] to automatically track guest `Lock`/`RLock`/`RWLock` leases
    /// over `/run/rvisor/data` and fail closed once [`LeaseGuardian::is_frozen`] trips.
    pub fn with_guardian(mut self, guardian: Arc<LeaseGuardian>) -> Self {
        self.guardian = Some(guardian);
        self
    }

    /// Configure the safety lead time before server lock TTL expiration used when recording
    /// guest-acquired leases into the attached [`LeaseGuardian`].
    ///
    /// Clamped to at least 1 nanosecond so every tracked lease enforces a strictly-before-expiry
    /// stop lead time.
    pub fn with_guardian_safety_margin(mut self, margin: Duration) -> Self {
        self.guardian_safety_margin = margin.max(Duration::from_nanos(1));
        self
    }
}

/// Sandbox-wide scope state shared across all open descriptions of one [`super::DataFile`].
pub(crate) struct ScopeState {
    namespace: String,
    allowed_objects: RwLock<HashSet<u64>>,
    allowed_sessions: RwLock<HashSet<u64>>,
    /// Lock object kinds (`Lock=5`, `RLock=6`, `RWLock=7`) captured from `CreateOrOpenObject`.
    lock_kinds: RwLock<HashMap<u64, u8>>,
    guardian: Option<Arc<LeaseGuardian>>,
    guardian_safety_margin: Duration,
}

impl ScopeState {
    pub(crate) fn new(scope: DataScope) -> Arc<Self> {
        let objects: HashSet<u64> = scope
            .allowed_objects
            .into_iter()
            .take(MAX_TRACKED_IDS)
            .collect();
        let guardian_safety_margin = scope.guardian_safety_margin.max(Duration::from_nanos(1));
        Arc::new(Self {
            namespace: scope.namespace,
            allowed_objects: RwLock::new(objects),
            allowed_sessions: RwLock::new(HashSet::new()),
            lock_kinds: RwLock::new(HashMap::new()),
            guardian: scope.guardian,
            guardian_safety_margin,
        })
    }

    pub(super) fn is_object_allowed(&self, id: u64) -> bool {
        self.allowed_objects
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    pub(super) fn allow_object(&self, id: u64) {
        let mut set = self
            .allowed_objects
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if set.len() < MAX_TRACKED_IDS {
            set.insert(id);
        }
    }

    pub(super) fn record_lock_kind(&self, id: u64, kind_raw: u8) {
        if matches!(
            kind_raw,
            OBJECT_KIND_LOCK | OBJECT_KIND_RLOCK | OBJECT_KIND_RWLOCK
        ) {
            let mut map = self.lock_kinds.write().unwrap_or_else(|e| e.into_inner());
            if map.len() < MAX_TRACKED_IDS || map.contains_key(&id) {
                map.insert(id, kind_raw);
            }
        }
    }

    pub(super) fn lock_kind(&self, id: u64) -> Option<u8> {
        self.lock_kinds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .copied()
    }

    pub(crate) fn guardian(&self) -> Option<&Arc<LeaseGuardian>> {
        self.guardian.as_ref()
    }

    pub(super) fn has_guardian(&self) -> bool {
        self.guardian.is_some()
    }

    pub(super) fn guardian_safety_margin(&self) -> Duration {
        self.guardian_safety_margin
    }

    pub(crate) fn is_guardian_frozen(&self) -> bool {
        self.guardian.as_ref().is_some_and(|g| g.is_frozen())
    }

    pub(super) fn is_session_allowed(&self, id: u64) -> bool {
        self.allowed_sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    pub(super) fn allow_session(&self, id: u64) {
        let mut set = self
            .allowed_sessions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if set.len() < MAX_TRACKED_IDS {
            set.insert(id);
        }
    }

    pub(crate) fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Clear all granted object and session IDs (used on snapshot/clone so a clone cannot
    /// inherit parent `object_id` or `session_id` access).
    pub(crate) fn clear_grants(&self) {
        self.allowed_objects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.allowed_sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.lock_kinds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Current `(allowed_objects, allowed_sessions)` counts.
    pub(crate) fn grant_counts(&self) -> (usize, usize) {
        let objs = self
            .allowed_objects
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let sess = self
            .allowed_sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        (objs, sess)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum OpcodeClass {
    Passthrough,
    OpenSession,
    SessionIdPrefix,
    CreateOrOpen,
    OpenObject,
    ObjectIdPrefix,
    Forbidden,
}

pub(crate) const fn is_guest_opcode(op: u16) -> bool {
    !matches!(classify_opcode(op), OpcodeClass::Forbidden)
}

pub(crate) const fn is_object_prefixed_opcode(op: u16) -> bool {
    matches!(classify_opcode(op), OpcodeClass::ObjectIdPrefix)
}

pub(super) const fn classify_opcode(op: u16) -> OpcodeClass {
    match op {
        OP_HELLO | OP_PING | OP_CANCEL_STREAM => OpcodeClass::Passthrough,
        OP_OPEN_SESSION => OpcodeClass::OpenSession,
        OP_HEARTBEAT_SESSION | OP_CLOSE_SESSION => OpcodeClass::SessionIdPrefix,
        OP_CREATE_OR_OPEN => OpcodeClass::CreateOrOpen,
        OP_OPEN_OBJECT => OpcodeClass::OpenObject,
        OP_RING_APPEND..=OP_RING_STATS
        | OP_QUEUE_PUT..=OP_QUEUE_NACK
        | OP_QUEUE_STATS
        | OP_QUEUE_PEEK
        | OP_DICT_GET..=OP_DICT_SCAN
        | OP_COUNTER_ADD..=OP_COUNTER_CAS
        | OP_LOCK_ACQUIRE..=OP_LOCK_CHECK
        | OP_FUTURE_RESOLVE..=OP_FUTURE_ACK_NOTIFICATION => OpcodeClass::ObjectIdPrefix,
        _ => OpcodeClass::Forbidden,
    }
}

/// Extract `(namespace, kind)` from an `OpenObject` (`0x000C`) payload:
/// `namespace: str, name: str, kind: u8` (exact length, rejecting trailing bytes).
pub(super) fn parse_open_object_scope_fields(payload: &[u8]) -> Option<(&str, u8)> {
    let mut off = 0usize;
    let ns_len = read_u32(payload, &mut off)? as usize;
    let ns_bytes = read_slice(payload, &mut off, ns_len)?;
    let namespace = std::str::from_utf8(ns_bytes).ok()?;
    let name_len = read_u32(payload, &mut off)? as usize;
    let _name_bytes = read_slice(payload, &mut off, name_len)?;
    let kind_raw = read_slice(payload, &mut off, 1)?[0];
    if off != payload.len() {
        return None;
    }
    Some((namespace, kind_raw))
}

/// Extract `(kind, namespace, session_id)` from a `CreateOrOpenObject` (`0x0006`) payload:
/// `kind: u8, namespace: str, name: str, session_id: u64, ...`
pub(super) fn parse_create_or_open_scope_fields(payload: &[u8]) -> Option<(u8, &str, u64)> {
    let mut off = 0usize;
    if payload.is_empty() {
        return None;
    }
    let kind_raw = payload[0];
    off += 1;
    let ns_len = read_u32(payload, &mut off)? as usize;
    let ns_bytes = read_slice(payload, &mut off, ns_len)?;
    let namespace = std::str::from_utf8(ns_bytes).ok()?;
    let name_len = read_u32(payload, &mut off)? as usize;
    let _name_bytes = read_slice(payload, &mut off, name_len)?;
    let sid_bytes = read_slice(payload, &mut off, 8)?;
    let session_id = u64::from_le_bytes(sid_bytes.try_into().ok()?);
    Some((kind_raw, namespace, session_id))
}

pub(super) struct ParsedLockRequest<'a> {
    pub(super) holder_id: &'a str,
    pub(super) mode: u8,
    pub(super) ttl_ms: u64,
    pub(super) fencing_token: u64,
}

/// Strictly parse `LockAcquire` (`0x0501`), `LockRelease` (`0x0502`), or `LockRenew` (`0x0503`)
/// request payloads, rejecting truncated or trailing bytes.
pub(super) fn parse_lock_request_fields(
    opcode: u16,
    payload: &[u8],
) -> Option<ParsedLockRequest<'_>> {
    let mut off = 8usize; // object_id already validated
    let holder_len = read_u32(payload, &mut off)? as usize;
    let holder_bytes = read_slice(payload, &mut off, holder_len)?;
    let holder_id = std::str::from_utf8(holder_bytes).ok()?;
    match opcode {
        OP_LOCK_ACQUIRE => {
            let mode = read_slice(payload, &mut off, 1)?[0];
            let ttl_ms = read_u64(payload, &mut off)?;
            let _wait_ms = read_u32(payload, &mut off)?;
            if off != payload.len() {
                return None;
            }
            Some(ParsedLockRequest {
                holder_id,
                mode,
                ttl_ms,
                fencing_token: 0,
            })
        }
        OP_LOCK_RELEASE => {
            let fencing_token = read_u64(payload, &mut off)?;
            if off != payload.len() {
                return None;
            }
            Some(ParsedLockRequest {
                holder_id,
                mode: 0,
                ttl_ms: 0,
                fencing_token,
            })
        }
        OP_LOCK_RENEW => {
            let fencing_token = read_u64(payload, &mut off)?;
            let ttl_ms = read_u64(payload, &mut off)?;
            if off != payload.len() {
                return None;
            }
            Some(ParsedLockRequest {
                holder_id,
                mode: 0,
                ttl_ms,
                fencing_token,
            })
        }
        _ => None,
    }
}

fn read_u32(buf: &[u8], off: &mut usize) -> Option<u32> {
    let s = read_slice(buf, off, 4)?;
    Some(u32::from_le_bytes(s.try_into().ok()?))
}

fn read_u64(buf: &[u8], off: &mut usize) -> Option<u64> {
    let s = read_slice(buf, off, 8)?;
    Some(u64::from_le_bytes(s.try_into().ok()?))
}

pub(super) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn read_slice<'a>(buf: &'a [u8], off: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = off.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    let slice = &buf[*off..end];
    *off = end;
    Some(slice)
}

/// Encode a standard `RVDT` v2 error response frame (`msg: str` payload).
pub(super) fn make_error_frame(opcode: u16, stream_id: u64, status: u16, msg: &str) -> Vec<u8> {
    let msg_bytes = msg.as_bytes();
    let payload_len = 4 + msg_bytes.len();
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload_len);
    out.extend_from_slice(&DATA_FRAME_MAGIC);
    out.extend_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
    out.extend_from_slice(&(FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&status.to_le_bytes());
    out.extend_from_slice(&stream_id.to_le_bytes());
    out.extend_from_slice(&(payload_len as u32).to_le_bytes());
    out.extend_from_slice(&(msg_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(msg_bytes);
    out
}
