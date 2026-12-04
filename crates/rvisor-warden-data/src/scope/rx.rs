//! Upstream `RVDT` response stream observer and `LeaseGuardian` capture application.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use rvisor_protocol::FencingToken;
use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_RESPONSE, FRAME_HEADER_LEN, MAX_DATA_FRAME_LEN,
    OP_CREATE_OR_OPEN, OP_LOCK_ACQUIRE, OP_LOCK_RELEASE, OP_LOCK_RENEW, OP_OPEN_OBJECT,
    OP_OPEN_SESSION, STATUS_OK,
};

use super::super::guardian::{HeldLeaseRecord, LeaseKind};
use super::{
    LOCK_ACQUIRE_RESP_LEN, LOCK_MODE_REENTRANT, LOCK_MODE_SHARED, LOCK_RELEASE_RESP_LEN,
    LOCK_RENEW_RESP_LEN, MAX_CAPTURE_BYTES, OBJECT_KIND_RLOCK, OBJECT_KIND_RWLOCK,
    OPEN_OBJECT_RESP_KIND_LEN, ScopeState,
};

/// In-flight guest lock RPC awaiting its upstream `RVDT` reply on the same `(stream_id, opcode)`.
#[derive(Clone, Debug)]
pub(super) struct PendingLockOp {
    pub(super) opcode: u16,
    pub(super) object_id: u64,
    pub(super) holder_id: String,
    /// Wire `LockMode` byte (`1 = Exclusive`, `2 = Reentrant`, `3 = Shared`) for `LockAcquire`.
    pub(super) mode: u8,
    /// Requested TTL in ms (`0` = server object default) for `LockAcquire` / `LockRenew`.
    pub(super) ttl_ms: u64,
    /// Request fencing token for `LockRelease` / `LockRenew`.
    pub(super) fencing_token: u64,
    /// Monotonic timestamp captured strictly BEFORE forwarding the request to the host socket.
    pub(super) send_instant: Instant,
    /// Wall-clock Unix ms captured BEFORE forwarding (fallback only when `ttl_ms == 0`).
    pub(super) send_wall_ms: u64,
}

#[derive(Clone, Debug)]
pub(super) enum CaptureKind {
    Object { kind_raw: u8, read_resp_kind: bool },
    Session,
    LockAcquire(PendingLockOp),
    LockRenew(PendingLockOp),
    LockRelease(PendingLockOp),
}

impl CaptureKind {
    pub(super) const fn target_len(&self) -> usize {
        match self {
            Self::Object {
                read_resp_kind: true,
                ..
            } => OPEN_OBJECT_RESP_KIND_LEN,
            Self::Object {
                read_resp_kind: false,
                ..
            }
            | Self::Session => 8,
            Self::LockAcquire(_) => LOCK_ACQUIRE_RESP_LEN,
            Self::LockRenew(_) => LOCK_RENEW_RESP_LEN,
            Self::LockRelease(_) => LOCK_RELEASE_RESP_LEN,
        }
    }
}

pub(super) struct RxTracker {
    hdr: [u8; FRAME_HEADER_LEN],
    hdr_len: usize,
    body_rem: usize,
    capture: Option<CaptureKind>,
    cap_buf: [u8; MAX_CAPTURE_BYTES],
    cap_len: usize,
    desynced: bool,
}

impl RxTracker {
    pub(super) const fn new() -> Self {
        Self {
            hdr: [0u8; FRAME_HEADER_LEN],
            hdr_len: 0,
            body_rem: 0,
            capture: None,
            cap_buf: [0u8; MAX_CAPTURE_BYTES],
            cap_len: 0,
            desynced: false,
        }
    }

    pub(super) const fn at_frame_boundary(&self) -> bool {
        !self.desynced && self.hdr_len == 0 && self.body_rem == 0
    }

    /// Observe bytes read from the upstream server, capturing `object_id` / `session_id`
    /// from `Ok` replies to tracked `CreateOrOpenObject` / `OpenSession` streams, and
    /// updating the attached [`super::super::guardian::LeaseGuardian`] on `Ok` replies to
    /// tracked lock RPCs.
    pub(super) fn observe(
        &mut self,
        mut bytes: &[u8],
        scope: &ScopeState,
        pending_creates: &mut HashMap<u64, (u16, u8)>,
        pending_sessions: &mut HashSet<u64>,
        pending_locks: &mut HashMap<u64, PendingLockOp>,
    ) {
        if self.desynced {
            return;
        }
        while !bytes.is_empty() {
            if self.body_rem > 0 {
                let take = bytes.len().min(self.body_rem);
                if let Some(target_len) = self.capture.as_ref().map(CaptureKind::target_len) {
                    let need = target_len - self.cap_len;
                    let copy = take.min(need);
                    self.cap_buf[self.cap_len..self.cap_len + copy].copy_from_slice(&bytes[..copy]);
                    self.cap_len += copy;
                    if self.cap_len == target_len
                        && let Some(kind) = self.capture.take()
                    {
                        apply_capture(kind, &self.cap_buf[..target_len], scope);
                    }
                }
                self.body_rem -= take;
                bytes = &bytes[take..];
                continue;
            }
            let need = FRAME_HEADER_LEN - self.hdr_len;
            let take = bytes.len().min(need);
            self.hdr[self.hdr_len..self.hdr_len + take].copy_from_slice(&bytes[..take]);
            self.hdr_len += take;
            bytes = &bytes[take..];
            if self.hdr_len == FRAME_HEADER_LEN {
                self.hdr_len = 0;
                let version = u16::from_le_bytes([self.hdr[4], self.hdr[5]]);
                let flags = u16::from_le_bytes([self.hdr[6], self.hdr[7]]);
                let opcode = u16::from_le_bytes([self.hdr[8], self.hdr[9]]);
                let status = u16::from_le_bytes([self.hdr[10], self.hdr[11]]);
                let stream_id = u64::from_le_bytes(self.hdr[12..20].try_into().unwrap());
                let payload_len = u32::from_le_bytes(self.hdr[20..24].try_into().unwrap());
                if self.hdr[0..4] != DATA_FRAME_MAGIC
                    || version != DATA_PROTO_VERSION
                    || (flags & FLAG_RESPONSE) == 0
                    || payload_len > MAX_DATA_FRAME_LEN
                {
                    self.desynced = true;
                    return;
                }
                let payload_len = payload_len as usize;
                self.body_rem = payload_len;
                self.cap_len = 0;
                // Match BOTH opcode and stream_id so a pipelined Ping (or mismatched opcode)
                // reusing the same stream_id can never forge an allowed ID or corrupt
                // LeaseGuardian.
                self.capture = if matches!(opcode, OP_CREATE_OR_OPEN | OP_OPEN_OBJECT)
                    && pending_creates
                        .get(&stream_id)
                        .is_some_and(|&(expected_op, _)| expected_op == opcode)
                {
                    let (_, kind_raw) = pending_creates.remove(&stream_id).expect("checked");
                    if status == STATUS_OK && payload_len >= 8 {
                        let read_resp_kind = opcode == OP_OPEN_OBJECT
                            && kind_raw == 0
                            && payload_len >= OPEN_OBJECT_RESP_KIND_LEN;
                        Some(CaptureKind::Object {
                            kind_raw,
                            read_resp_kind,
                        })
                    } else {
                        None
                    }
                } else if opcode == OP_OPEN_SESSION && pending_sessions.remove(&stream_id) {
                    (status == STATUS_OK && payload_len >= 8).then_some(CaptureKind::Session)
                } else if matches!(opcode, OP_LOCK_ACQUIRE | OP_LOCK_RELEASE | OP_LOCK_RENEW)
                    && pending_locks
                        .get(&stream_id)
                        .is_some_and(|op| op.opcode == opcode)
                {
                    let op = pending_locks.remove(&stream_id).expect("checked");
                    if status == STATUS_OK {
                        match opcode {
                            OP_LOCK_ACQUIRE if payload_len >= LOCK_ACQUIRE_RESP_LEN => {
                                Some(CaptureKind::LockAcquire(op))
                            }
                            OP_LOCK_RENEW if payload_len >= LOCK_RENEW_RESP_LEN => {
                                Some(CaptureKind::LockRenew(op))
                            }
                            OP_LOCK_RELEASE if payload_len >= LOCK_RELEASE_RESP_LEN => {
                                Some(CaptureKind::LockRelease(op))
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
            }
        }
    }
}

pub(super) fn apply_capture(kind: CaptureKind, buf: &[u8], scope: &ScopeState) {
    match kind {
        CaptureKind::Object {
            kind_raw,
            read_resp_kind,
        } => {
            let id = u64::from_le_bytes(buf[0..8].try_into().unwrap());
            let effective_kind = if read_resp_kind { buf[9] } else { kind_raw };
            scope.allow_object(id);
            scope.record_lock_kind(id, effective_kind);
        }
        CaptureKind::Session => {
            let id = u64::from_le_bytes(buf[0..8].try_into().unwrap());
            scope.allow_session(id);
        }
        CaptureKind::LockAcquire(op) => {
            let Some(guardian) = scope.guardian() else {
                return;
            };
            let fencing_token = u64::from_le_bytes(buf[0..8].try_into().unwrap());
            let expires_at_ms = u64::from_le_bytes(buf[8..16].try_into().unwrap());
            let reentrant_depth = u32::from_le_bytes(buf[16..20].try_into().unwrap());
            let effective_ttl_ms = if op.ttl_ms > 0 {
                op.ttl_ms
            } else {
                expires_at_ms.saturating_sub(op.send_wall_ms)
            };
            let monotonic_deadline = op
                .send_instant
                .checked_add(Duration::from_millis(effective_ttl_ms))
                .unwrap_or(op.send_instant);
            let lease_kind =
                resolve_lease_kind(scope.lock_kind(op.object_id), op.mode, reentrant_depth);
            let record = HeldLeaseRecord::new(
                op.object_id,
                op.holder_id,
                lease_kind,
                FencingToken(fencing_token),
                monotonic_deadline,
                expires_at_ms,
                scope.guardian_safety_margin(),
            )
            .with_reentrant_depth(reentrant_depth);
            let _ = guardian.apply_server_acquire(record);
        }
        CaptureKind::LockRenew(op) => {
            let Some(guardian) = scope.guardian() else {
                return;
            };
            let fencing_token = u64::from_le_bytes(buf[0..8].try_into().unwrap());
            let expires_at_ms = u64::from_le_bytes(buf[8..16].try_into().unwrap());
            let effective_ttl_ms = if op.ttl_ms > 0 {
                op.ttl_ms
            } else {
                expires_at_ms.saturating_sub(op.send_wall_ms)
            };
            let new_monotonic_deadline = op
                .send_instant
                .checked_add(Duration::from_millis(effective_ttl_ms))
                .unwrap_or(op.send_instant);
            let _ = guardian.apply_server_renew(
                op.object_id,
                &op.holder_id,
                FencingToken(fencing_token),
                new_monotonic_deadline,
                expires_at_ms,
            );
        }
        CaptureKind::LockRelease(op) => {
            let Some(guardian) = scope.guardian() else {
                return;
            };
            let remaining_depth = u32::from_le_bytes(buf[0..4].try_into().unwrap());
            let tok = FencingToken(op.fencing_token);
            let _ =
                guardian.apply_server_release(op.object_id, &op.holder_id, tok, remaining_depth);
        }
    }
}

const fn resolve_lease_kind(object_kind: Option<u8>, mode: u8, reentrant_depth: u32) -> LeaseKind {
    match object_kind {
        Some(OBJECT_KIND_RLOCK) => LeaseKind::RLock,
        Some(OBJECT_KIND_RWLOCK) => {
            if mode == LOCK_MODE_SHARED {
                LeaseKind::RWLockRead
            } else {
                LeaseKind::RWLockWrite
            }
        }
        _ => {
            if mode == LOCK_MODE_REENTRANT || reentrant_depth > 1 {
                LeaseKind::RLock
            } else if mode == LOCK_MODE_SHARED {
                LeaseKind::RWLockRead
            } else {
                LeaseKind::Lock
            }
        }
    }
}
