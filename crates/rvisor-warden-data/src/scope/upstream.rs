//! Stateless synchronous single-frame scope & `LeaseGuardian` filter for
//! [`super::super::WorkerRelayDataFile`]'s upstream relay path.

use std::time::Instant;

use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_CANCEL, FLAG_GRANT, FLAG_RESPONSE, FRAME_HEADER_LEN,
    KNOWN_FLAGS_MASK, MAX_DATA_FRAME_LEN, OP_CANCEL_STREAM, OP_CREATE_OR_OPEN, OP_LOCK_ACQUIRE,
    OP_LOCK_RELEASE, OP_LOCK_RENEW, OP_OPEN_OBJECT, OP_OPEN_SESSION, STATUS_INVALID_ARGUMENT,
    STATUS_INVALID_FRAME, STATUS_OK, STATUS_UNAUTHORIZED,
};

use super::rx::{CaptureKind, PendingLockOp, apply_capture};
use super::{
    MAX_CREATE_PAYLOAD, MAX_LOCK_PAYLOAD, MIN_CREATE_PAYLOAD, MIN_LOCK_ACQUIRE_PAYLOAD,
    MIN_LOCK_RELEASE_PAYLOAD, MIN_LOCK_RENEW_PAYLOAD, MIN_OPEN_PAYLOAD, OPEN_OBJECT_RESP_KIND_LEN,
    OpcodeClass, ScopeState, classify_opcode, make_error_frame, parse_create_or_open_scope_fields,
    parse_lock_request_fields, parse_open_object_scope_fields, unix_now_ms,
};

/// Action returned by [`UpstreamFrameFilter::check_upstream_request`] for one validated
/// synchronous `RVDT` v2 request frame.
#[derive(Debug)]
pub(crate) struct UpstreamRequestAction {
    /// Target `object_id` hint for `WardenDataClient::upstream_relay` (`0` when not object-scoped).
    pub(crate) target_object_id: u64,
    pending: Option<PendingUpstreamCapture>,
}

#[derive(Debug)]
enum PendingUpstreamCapture {
    Create { stream_id: u64, kind_raw: u8 },
    OpenObject { stream_id: u64, kind_raw: u8 },
    Session { stream_id: u64 },
    Lock { stream_id: u64, op: PendingLockOp },
}

/// Stateless synchronous single-frame scope & [`super::super::LeaseGuardian`] filter for
/// [`super::super::WorkerRelayDataFile`]'s upstream relay path.
///
/// Reuses the exact same guest opcode allowlist ([`classify_opcode`]), namespace/session/object
/// authorization rules, payload parsers, and [`apply_capture`] response observer as
/// [`super::ConnFilter`].
pub(crate) struct UpstreamFrameFilter;

impl UpstreamFrameFilter {
    /// Validate one complete `RVDT` v2 request frame against `scope`.
    ///
    /// On success, returns [`UpstreamRequestAction`] carrying the target `object_id` (if any) and
    /// any pending response capture (including a conservatively anchored `send_instant` for lock
    /// requests). On rejection, returns an encoded `RVDT` v2 error response frame ready to push
    /// directly back to the guest.
    pub(crate) fn check_upstream_request(
        scope: &ScopeState,
        raw_frame: &[u8],
    ) -> Result<UpstreamRequestAction, Vec<u8>> {
        if raw_frame.len() < FRAME_HEADER_LEN {
            return Err(make_error_frame(
                0,
                0,
                STATUS_INVALID_FRAME,
                "truncated RVDT request header",
            ));
        }

        let magic = &raw_frame[0..4];
        let version = u16::from_le_bytes([raw_frame[4], raw_frame[5]]);
        let flags = u16::from_le_bytes([raw_frame[6], raw_frame[7]]);
        let opcode = u16::from_le_bytes([raw_frame[8], raw_frame[9]]);
        let status = u16::from_le_bytes([raw_frame[10], raw_frame[11]]);
        let stream_id = u64::from_le_bytes(raw_frame[12..20].try_into().unwrap());
        let payload_len = u32::from_le_bytes(raw_frame[20..24].try_into().unwrap()) as usize;

        if magic != DATA_FRAME_MAGIC
            || version != DATA_PROTO_VERSION
            || (flags & !KNOWN_FLAGS_MASK) != 0
            || (flags & (FLAG_RESPONSE | FLAG_GRANT)) != 0
            || status != STATUS_OK
            || payload_len > MAX_DATA_FRAME_LEN as usize
            || FRAME_HEADER_LEN.checked_add(payload_len) != Some(raw_frame.len())
        {
            let sid = if magic == DATA_FRAME_MAGIC {
                stream_id
            } else {
                0
            };
            return Err(make_error_frame(
                opcode,
                sid,
                STATUS_INVALID_FRAME,
                "invalid RVDT request header",
            ));
        }

        if scope.is_guardian_frozen() {
            return Err(make_error_frame(
                opcode,
                stream_id,
                STATUS_UNAUTHORIZED,
                "lease guardian frozen",
            ));
        }

        let payload = &raw_frame[FRAME_HEADER_LEN..];
        let class = classify_opcode(opcode);
        if class == OpcodeClass::Forbidden {
            return Err(make_error_frame(
                opcode,
                stream_id,
                STATUS_UNAUTHORIZED,
                "opcode not permitted in sandbox scope",
            ));
        }

        if (flags & FLAG_CANCEL) != 0 && opcode != OP_CANCEL_STREAM {
            if !payload.is_empty() {
                return Err(make_error_frame(
                    opcode,
                    stream_id,
                    STATUS_INVALID_FRAME,
                    "FLAG_CANCEL request must have empty payload",
                ));
            }
            return Ok(UpstreamRequestAction {
                target_object_id: 0,
                pending: None,
            });
        }

        match class {
            OpcodeClass::Passthrough => Ok(UpstreamRequestAction {
                target_object_id: 0,
                pending: None,
            }),
            OpcodeClass::OpenSession => Ok(UpstreamRequestAction {
                target_object_id: 0,
                pending: Some(PendingUpstreamCapture::Session { stream_id }),
            }),
            OpcodeClass::SessionIdPrefix => {
                if payload.len() < 8 {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_INVALID_FRAME,
                        "truncated session request payload",
                    ));
                }
                let session_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                if !scope.is_session_allowed(session_id) {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_UNAUTHORIZED,
                        "session not owned by this sandbox",
                    ));
                }
                Ok(UpstreamRequestAction {
                    target_object_id: 0,
                    pending: None,
                })
            }
            OpcodeClass::CreateOrOpen => {
                if payload.len() < MIN_CREATE_PAYLOAD {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_INVALID_FRAME,
                        "truncated CreateOrOpenObject payload",
                    ));
                }
                if payload.len() > MAX_CREATE_PAYLOAD {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_INVALID_ARGUMENT,
                        "CreateOrOpenObject payload exceeds sandbox limit",
                    ));
                }
                let Some((kind_raw, namespace, session_id)) =
                    parse_create_or_open_scope_fields(payload)
                else {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_INVALID_FRAME,
                        "malformed CreateOrOpenObject payload",
                    ));
                };
                if namespace != scope.namespace() {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_UNAUTHORIZED,
                        "namespace not permitted in sandbox scope",
                    ));
                }
                if session_id != 0 && !scope.is_session_allowed(session_id) {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_UNAUTHORIZED,
                        "session not owned by this sandbox",
                    ));
                }
                Ok(UpstreamRequestAction {
                    target_object_id: 0,
                    pending: Some(PendingUpstreamCapture::Create {
                        stream_id,
                        kind_raw,
                    }),
                })
            }
            OpcodeClass::OpenObject => {
                if payload.len() < MIN_OPEN_PAYLOAD {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_INVALID_FRAME,
                        "truncated OpenObject payload",
                    ));
                }
                if payload.len() > MAX_CREATE_PAYLOAD {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_INVALID_ARGUMENT,
                        "OpenObject payload exceeds sandbox limit",
                    ));
                }
                let Some((namespace, kind_raw)) = parse_open_object_scope_fields(payload) else {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_INVALID_FRAME,
                        "malformed OpenObject payload",
                    ));
                };
                if namespace != scope.namespace() {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_UNAUTHORIZED,
                        "namespace not permitted in sandbox scope",
                    ));
                }
                Ok(UpstreamRequestAction {
                    target_object_id: 0,
                    pending: Some(PendingUpstreamCapture::OpenObject {
                        stream_id,
                        kind_raw,
                    }),
                })
            }
            OpcodeClass::ObjectIdPrefix => {
                if payload.len() < 8 {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_INVALID_FRAME,
                        "truncated object request payload",
                    ));
                }
                let object_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                if !scope.is_object_allowed(object_id) {
                    return Err(make_error_frame(
                        opcode,
                        stream_id,
                        STATUS_UNAUTHORIZED,
                        "object not permitted in sandbox scope",
                    ));
                }
                if scope.has_guardian()
                    && matches!(opcode, OP_LOCK_ACQUIRE | OP_LOCK_RELEASE | OP_LOCK_RENEW)
                {
                    let min_len = match opcode {
                        OP_LOCK_ACQUIRE => MIN_LOCK_ACQUIRE_PAYLOAD,
                        OP_LOCK_RELEASE => MIN_LOCK_RELEASE_PAYLOAD,
                        OP_LOCK_RENEW => MIN_LOCK_RENEW_PAYLOAD,
                        _ => unreachable!(),
                    };
                    if payload.len() < min_len {
                        return Err(make_error_frame(
                            opcode,
                            stream_id,
                            STATUS_INVALID_FRAME,
                            "truncated lock request payload",
                        ));
                    }
                    if payload.len() > MAX_LOCK_PAYLOAD {
                        return Err(make_error_frame(
                            opcode,
                            stream_id,
                            STATUS_INVALID_ARGUMENT,
                            "lock request payload exceeds sandbox limit",
                        ));
                    }
                    let Some(parsed) = parse_lock_request_fields(opcode, payload) else {
                        return Err(make_error_frame(
                            opcode,
                            stream_id,
                            STATUS_INVALID_FRAME,
                            "malformed lock request payload",
                        ));
                    };
                    let send_instant = Instant::now();
                    let send_wall_ms = if parsed.ttl_ms == 0 && opcode != OP_LOCK_RELEASE {
                        unix_now_ms()
                    } else {
                        0
                    };
                    return Ok(UpstreamRequestAction {
                        target_object_id: object_id,
                        pending: Some(PendingUpstreamCapture::Lock {
                            stream_id,
                            op: PendingLockOp {
                                opcode,
                                object_id,
                                holder_id: parsed.holder_id.to_owned(),
                                mode: parsed.mode,
                                ttl_ms: parsed.ttl_ms,
                                fencing_token: parsed.fencing_token,
                                send_instant,
                                send_wall_ms,
                            },
                        }),
                    });
                }
                Ok(UpstreamRequestAction {
                    target_object_id: object_id,
                    pending: None,
                })
            }
            OpcodeClass::Forbidden => unreachable!("handled above"),
        }
    }

    /// Observe a validated upstream `RVDT` v2 reply frame, applying any pending object/session
    /// grant or [`super::super::LeaseGuardian`] transition via [`apply_capture`].
    pub(crate) fn observe_upstream_reply(
        scope: &ScopeState,
        action: UpstreamRequestAction,
        reply_frame: &[u8],
    ) {
        let Some(pending) = action.pending else {
            return;
        };
        if reply_frame.len() < FRAME_HEADER_LEN {
            return;
        }
        let version = u16::from_le_bytes([reply_frame[4], reply_frame[5]]);
        let flags = u16::from_le_bytes([reply_frame[6], reply_frame[7]]);
        let opcode = u16::from_le_bytes([reply_frame[8], reply_frame[9]]);
        let status = u16::from_le_bytes([reply_frame[10], reply_frame[11]]);
        let stream_id = u64::from_le_bytes(reply_frame[12..20].try_into().unwrap());
        let payload_len = u32::from_le_bytes(reply_frame[20..24].try_into().unwrap()) as usize;
        if reply_frame[0..4] != DATA_FRAME_MAGIC
            || version != DATA_PROTO_VERSION
            || (flags & FLAG_RESPONSE) == 0
            || status != STATUS_OK
            || FRAME_HEADER_LEN.checked_add(payload_len) != Some(reply_frame.len())
        {
            return;
        }
        let payload = &reply_frame[FRAME_HEADER_LEN..];
        let capture = match pending {
            PendingUpstreamCapture::Create {
                stream_id: expected_sid,
                kind_raw,
            } if opcode == OP_CREATE_OR_OPEN && stream_id == expected_sid => CaptureKind::Object {
                kind_raw,
                read_resp_kind: false,
            },
            PendingUpstreamCapture::OpenObject {
                stream_id: expected_sid,
                kind_raw,
            } if opcode == OP_OPEN_OBJECT && stream_id == expected_sid => CaptureKind::Object {
                kind_raw,
                read_resp_kind: kind_raw == 0 && payload.len() >= OPEN_OBJECT_RESP_KIND_LEN,
            },
            PendingUpstreamCapture::Session {
                stream_id: expected_sid,
            } if opcode == OP_OPEN_SESSION && stream_id == expected_sid => CaptureKind::Session,
            PendingUpstreamCapture::Lock {
                stream_id: expected_sid,
                op,
            } if opcode == op.opcode && stream_id == expected_sid => match opcode {
                OP_LOCK_ACQUIRE => CaptureKind::LockAcquire(op),
                OP_LOCK_RENEW => CaptureKind::LockRenew(op),
                OP_LOCK_RELEASE => CaptureKind::LockRelease(op),
                _ => return,
            },
            _ => return,
        };
        let need = capture.target_len();
        if payload.len() >= need {
            apply_capture(capture, &payload[..need], scope);
        }
    }
}
