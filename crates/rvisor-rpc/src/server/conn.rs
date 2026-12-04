//! Per-connection `mio` event loop, frame parser, and inline/streaming dispatch.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::{Events, Interest, Poll, Token, Waker};

use super::handler::{LazyResponder, RequestContext, RpcHandler, RvrpServerConfig, UnaryAction};
use super::stream::ServerStream;
use crate::wire::{
    FLAG_ACK, FLAG_END_STREAM, FLAG_HALF_CLOSE, FLAG_NO_META, FRAME_CANCEL, FRAME_DATA,
    FRAME_END_STREAM, FRAME_GOAWAY, FRAME_HEADER_LEN, FRAME_HELLO, FRAME_OPEN, FRAME_PING,
    FRAME_WINDOW_UPDATE, FrameHeader, HelloPayload, MAX_HARD_FRAME_PAYLOAD,
    MAX_READ_BYTES_PER_TICK, MIN_PROTOCOL_VERSION, MioTransport, OutBuf, RawFrame, RpcError,
    StatusCode, StreamEvent, StreamState, decode_open_payload_with_flags,
    effective_read_cap_per_tick, encode_end_stream_payload, enqueue_frame, enqueue_frame_parts,
};

pub(super) struct ServerConnShared {
    pub(super) inner: Mutex<ServerConnInner>,
    pub(super) cv: Condvar,
    pub(super) waker: Waker,
    pub(super) closed: AtomicBool,
    pub(super) force_drop_tcp: AtomicBool,
    pub(super) draining: AtomicBool,
    pub(super) last_accepted_stream_id: AtomicU32,
    pub(super) active_streams: AtomicUsize,
}

pub(super) struct ServerConnInner {
    pub(super) outbound: OutBuf,
    pub(super) streams: HashMap<u32, StreamState>,
    pub(super) conn_send_window: usize,
    pub(super) conn_recv_unacked: usize,
    pub(super) peer_stream_window: usize,
    pub(super) local_stream_window: usize,
    pub(super) local_conn_window: usize,
    pub(super) max_message_bytes: usize,
    pub(super) handshake_done: bool,
    pub(super) draining: bool,
    pub(super) last_accepted_stream_id: u32,
    pub(super) active_handlers: usize,
}

struct ConnParseState {
    handshake_done: bool,
    max_message_bytes: usize,
    reply_slab: Vec<u8>,
    staged: Vec<StagedUnaryReply>,
    staged_stream_ids: HashSet<u32>,
}

struct StagedUnaryReply {
    stream_id: u32,
    durable: bool,
    result: Result<(usize, usize), RpcError>,
}

pub(super) fn run_server_conn(
    mut transport: MioTransport,
    cfg: RvrpServerConfig,
    handler: Arc<dyn RpcHandler>,
    registry: Arc<Mutex<Vec<Arc<ServerConnShared>>>>,
    server_stop: Arc<AtomicBool>,
    server_draining: Arc<AtomicBool>,
) {
    let Ok(mut poll) = Poll::new() else {
        return;
    };
    if transport
        .register(
            poll.registry(),
            Token(0),
            Interest::READABLE | Interest::WRITABLE,
        )
        .is_err()
    {
        return;
    }
    let Ok(waker) = Waker::new(poll.registry(), Token(1)) else {
        return;
    };

    let shared = Arc::new(ServerConnShared {
        inner: Mutex::new(ServerConnInner {
            outbound: OutBuf::with_capacity(65536),
            streams: HashMap::new(),
            conn_send_window: cfg.initial_conn_window as usize,
            conn_recv_unacked: 0,
            peer_stream_window: cfg.initial_stream_window as usize,
            local_stream_window: cfg.initial_stream_window as usize,
            local_conn_window: cfg.initial_conn_window as usize,
            max_message_bytes: cfg.max_message_bytes as usize,
            handshake_done: false,
            draining: false,
            last_accepted_stream_id: 0,
            active_handlers: 0,
        }),
        cv: Condvar::new(),
        waker,
        closed: AtomicBool::new(false),
        force_drop_tcp: AtomicBool::new(false),
        draining: AtomicBool::new(false),
        last_accepted_stream_id: AtomicU32::new(0),
        active_streams: AtomicUsize::new(0),
    });

    {
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        if server_stop.load(Ordering::Acquire) {
            return;
        }
        if server_draining.load(Ordering::Acquire) {
            let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.draining = true;
            shared.draining.store(true, Ordering::Release);
            let hdr = FrameHeader {
                frame_type: FRAME_GOAWAY,
                flags: 0,
                method_id: 0,
                stream_id: 0,
                payload_len: 0,
                aux: 0,
            };
            enqueue_frame_parts(&mut g.outbound, &hdr, &[]);
        }
        reg.push(Arc::clone(&shared));
    }

    let mut events = Events::with_capacity(64);
    let mut read_buf: Vec<u8> = Vec::with_capacity(65536);
    let mut read_pos: usize = 0;
    let mut handler_threads: Vec<JoinHandle<()>> = Vec::new();
    let mut hit_read_cap = false;
    let mut parse_state = ConnParseState {
        handshake_done: false,
        max_message_bytes: cfg.max_message_bytes as usize,
        reply_slab: Vec::with_capacity(16384),
        staged: Vec::with_capacity(64),
        staged_stream_ids: HashSet::with_capacity(64),
    };

    loop {
        if shared.closed.load(Ordering::Acquire)
            || shared.force_drop_tcp.load(Ordering::Acquire)
            || server_stop.load(Ordering::Acquire)
        {
            break;
        }
        let poll_timeout = if hit_read_cap {
            Duration::ZERO
        } else {
            Duration::from_millis(25)
        };
        if let Err(e) = poll.poll(&mut events, Some(poll_timeout)) {
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if shared.force_drop_tcp.load(Ordering::Acquire) || server_stop.load(Ordering::Acquire) {
            break;
        }

        let mut readable = hit_read_cap || events.is_empty();
        for ev in events.iter() {
            if ev.token() == Token(0) && ev.is_readable() {
                readable = true;
            }
        }

        hit_read_cap = false;
        if readable {
            let read_cap = effective_read_cap_per_tick(
                cfg.max_read_bytes_per_tick,
                parse_state.max_message_bytes,
            );
            match transport.drive_read_bounded(&mut read_buf, read_cap) {
                Ok((eof, capped)) => {
                    hit_read_cap = capped;
                    let parsed = parse_server_frames(
                        &shared,
                        &cfg,
                        &handler,
                        &read_buf,
                        &mut read_pos,
                        &mut handler_threads,
                        &mut parse_state,
                    );
                    if !parsed || eof {
                        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = transport.drive_write(&mut g.outbound);
                        break;
                    }
                    if read_pos > 0 {
                        if read_pos == read_buf.len() {
                            read_buf.clear();
                            read_pos = 0;
                        } else if read_pos >= 32768 {
                            read_buf.drain(..read_pos);
                            read_pos = 0;
                        }
                    }
                }
                Err(_) => break,
            }
        }

        {
            let write_ok = {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if transport.wants_write(&g.outbound) {
                    transport.drive_write(&mut g.outbound).is_ok()
                } else {
                    true
                }
            };
            if !write_ok {
                break;
            }
        }

        let done_draining = {
            let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.draining && g.active_handlers == 0 && !transport.wants_write(&g.outbound)
        };
        if done_draining {
            break;
        }
    }

    shared.closed.store(true, Ordering::Release);
    {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        for st in g.streams.values_mut() {
            st.cancelled.store(true, Ordering::Release);
        }
    }
    shared.cv.notify_all();
    drop(transport);

    for h in handler_threads {
        let _ = h.join();
    }
    let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
    reg.retain(|c| !Arc::ptr_eq(c, &shared));
}

const REPLY_SLAB_SHRINK_THRESHOLD: usize = 256 * 1024;
const REPLY_SLAB_RETAINED_CAP: usize = 64 * 1024;

fn flush_staged_unary_replies(
    shared: &Arc<ServerConnShared>,
    handler: &Arc<dyn RpcHandler>,
    state: &mut ConnParseState,
    saw_durable: &mut bool,
) {
    let durable_flush_err = if *saw_durable {
        handler.flush_durable_batch().err()
    } else {
        None
    };
    *saw_durable = false;
    if state.staged.is_empty() {
        state.staged_stream_ids.clear();
        return;
    }

    let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
    let lim = g.max_message_bytes;
    for item in state.staged.drain(..) {
        match item.result {
            Ok((start, end)) => {
                if item.durable
                    && let Some(ref flush_err) = durable_flush_err
                {
                    send_unary_reply_slice(
                        &mut g.outbound,
                        item.stream_id,
                        lim,
                        Err(flush_err.clone()),
                    );
                } else {
                    send_unary_reply_slice(
                        &mut g.outbound,
                        item.stream_id,
                        lim,
                        Ok(&state.reply_slab[start..end]),
                    );
                }
            }
            Err(err) => {
                send_unary_reply_slice(&mut g.outbound, item.stream_id, lim, Err(err));
            }
        }
    }
    state.staged_stream_ids.clear();
    state.reply_slab.clear();
    if state.reply_slab.capacity() > REPLY_SLAB_SHRINK_THRESHOLD {
        state.reply_slab.shrink_to(REPLY_SLAB_RETAINED_CAP);
    }
}

enum OpenOutcome {
    Continue,
    Durable,
    ProtocolViolation,
}

fn parse_server_frames(
    shared: &Arc<ServerConnShared>,
    cfg: &RvrpServerConfig,
    handler: &Arc<dyn RpcHandler>,
    buf: &[u8],
    pos: &mut usize,
    handler_threads: &mut Vec<JoinHandle<()>>,
    state: &mut ConnParseState,
) -> bool {
    let mut need_notify = false;
    let mut saw_durable = false;
    state.reply_slab.clear();
    state.staged.clear();
    state.staged_stream_ids.clear();

    while buf.len() - *pos >= FRAME_HEADER_LEN {
        let mut hdr_arr = [0u8; FRAME_HEADER_LEN];
        hdr_arr.copy_from_slice(&buf[*pos..*pos + FRAME_HEADER_LEN]);
        let hdr = FrameHeader::decode(&hdr_arr);
        if hdr.validate(MAX_HARD_FRAME_PAYLOAD as usize).is_err() {
            flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
            return false;
        }
        let plen = hdr.payload_len as usize;
        if buf.len() - *pos < FRAME_HEADER_LEN + plen {
            break;
        }
        let payload = &buf[*pos + FRAME_HEADER_LEN..*pos + FRAME_HEADER_LEN + plen];
        *pos += FRAME_HEADER_LEN + plen;

        // Enforce connect-time HELLO before any other frame, and reject duplicate
        // or ACK-flagged HELLO frames from clients (lock-free via connection-local state).
        if !state.handshake_done {
            if hdr.frame_type != FRAME_HELLO || (hdr.flags & FLAG_ACK) != 0 {
                return false;
            }
        } else if hdr.frame_type == FRAME_HELLO {
            flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
            return false;
        }

        // Enforce exact `max_message_bytes` on inbound RPC frames WITHOUT tearing down
        // the connection so sibling/subsequent RPCs continue cleanly.
        let max_msg = state.max_message_bytes;
        if (hdr.frame_type == FRAME_OPEN || hdr.frame_type == FRAME_DATA) && plen > max_msg {
            flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
            let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            let msg = format!("message size {plen} exceeds max_message_bytes {max_msg}");
            if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                st.recv_queue.push_back(StreamEvent::EndStream(
                    StatusCode::ResourceExhausted,
                    msg,
                    Vec::new(),
                ));
                st.cancelled.store(true, Ordering::Release);
                need_notify = true;
            } else {
                let f = RawFrame {
                    header: FrameHeader {
                        frame_type: FRAME_END_STREAM,
                        flags: 0,
                        method_id: 0,
                        stream_id: hdr.stream_id,
                        payload_len: msg.len() as u32,
                        aux: StatusCode::ResourceExhausted as u32,
                    },
                    payload: msg.into_bytes(),
                };
                enqueue_frame(&mut g.outbound, &f);
            }
            continue;
        }

        match hdr.frame_type {
            FRAME_HELLO => {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                let Ok(hp) = HelloPayload::decode(payload) else {
                    return false;
                };
                let effective_min = cfg.min_version.max(MIN_PROTOCOL_VERSION);
                let lo = hp.min_version.max(effective_min);
                let hi = hp.max_version.min(cfg.max_version);
                if lo > hi {
                    let msg = format!(
                        "incompatible RVRP version range [{}, {}] vs server [{}, {}]",
                        hp.min_version, hp.max_version, effective_min, cfg.max_version
                    );
                    let f = RawFrame {
                        header: FrameHeader {
                            frame_type: FRAME_GOAWAY,
                            flags: 0,
                            method_id: 0,
                            stream_id: 0,
                            payload_len: msg.len() as u32,
                            aux: 0,
                        },
                        payload: msg.into_bytes(),
                    };
                    enqueue_frame(&mut g.outbound, &f);
                    return false;
                }
                let negotiated = hi;
                let agreed_max_msg = hp.max_message_bytes.min(cfg.max_message_bytes);
                g.handshake_done = true;
                g.max_message_bytes = agreed_max_msg as usize;
                g.peer_stream_window = hp.initial_stream_window as usize;
                g.conn_send_window = hp.initial_conn_window as usize;
                state.handshake_done = true;
                state.max_message_bytes = agreed_max_msg as usize;

                let ack_hp = HelloPayload {
                    min_version: negotiated,
                    max_version: negotiated,
                    max_message_bytes: agreed_max_msg,
                    initial_stream_window: cfg.initial_stream_window,
                    initial_conn_window: cfg.initial_conn_window,
                };
                let ack_bytes = ack_hp.encode();
                let ack = RawFrame {
                    header: FrameHeader {
                        frame_type: FRAME_HELLO,
                        flags: FLAG_ACK,
                        method_id: 0,
                        stream_id: 0,
                        payload_len: ack_bytes.len() as u32,
                        aux: 0,
                    },
                    payload: ack_bytes,
                };
                enqueue_frame(&mut g.outbound, &ack);
            }
            FRAME_OPEN => {
                match handle_open_frame(
                    shared,
                    handler,
                    hdr,
                    payload,
                    handler_threads,
                    state,
                    &mut saw_durable,
                ) {
                    OpenOutcome::Continue => {}
                    OpenOutcome::Durable => saw_durable = true,
                    OpenOutcome::ProtocolViolation => {
                        flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
                        return false;
                    }
                }
                // Cap in-flight `reply_slab` growth mid-chunk to bound memory on dense pipelines.
                let slab_cap = state.max_message_bytes.max(MAX_READ_BYTES_PER_TICK);
                if state.reply_slab.len() >= slab_cap {
                    flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
                }
            }
            FRAME_DATA => {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                let max_buf = g.local_stream_window.saturating_mul(2).max(4096);
                if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                    if st.buffered_recv_bytes + payload.len() > max_buf {
                        st.cancelled.store(true, Ordering::Release);
                        st.recv_queue.push_back(StreamEvent::EndStream(
                            StatusCode::ResourceExhausted,
                            "peer violated stream flow-control window".to_owned(),
                            Vec::new(),
                        ));
                    } else {
                        if !payload.is_empty() {
                            st.buffered_recv_bytes += payload.len();
                            st.recv_queue.push_back(StreamEvent::Data(payload.to_vec()));
                        }
                        if (hdr.flags & FLAG_HALF_CLOSE) != 0 {
                            st.recv_queue.push_back(StreamEvent::HalfClose);
                        }
                    }
                    need_notify = true;
                }
            }
            FRAME_WINDOW_UPDATE => {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                let delta = hdr.aux as usize;
                if hdr.stream_id == 0 {
                    g.conn_send_window = g.conn_send_window.saturating_add(delta);
                } else if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                    st.send_window = st.send_window.saturating_add(delta);
                }
                need_notify = true;
            }
            FRAME_CANCEL => {
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(st) = g.streams.get_mut(&hdr.stream_id) {
                    st.cancelled.store(true, Ordering::Release);
                    st.recv_queue.push_back(StreamEvent::EndStream(
                        StatusCode::from_u32(hdr.aux),
                        "cancelled by peer".to_owned(),
                        Vec::new(),
                    ));
                    need_notify = true;
                }
            }
            FRAME_PING if (hdr.flags & FLAG_ACK) == 0 => {
                // Flush staged replies first so PING(ACK) never reorders ahead of prior RPCs.
                flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
                let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                let ack = RawFrame {
                    header: FrameHeader {
                        frame_type: FRAME_PING,
                        flags: FLAG_ACK,
                        method_id: 0,
                        stream_id: 0,
                        payload_len: 0,
                        aux: hdr.aux,
                    },
                    payload: Vec::new(),
                };
                enqueue_frame(&mut g.outbound, &ack);
            }
            _ => {}
        }
    }

    flush_staged_unary_replies(shared, handler, state, &mut saw_durable);
    if need_notify {
        shared.cv.notify_all();
    }
    true
}

pub(super) fn encode_bounded_end_stream_error(
    err: &RpcError,
    max_message_bytes: usize,
) -> (u8, Vec<u8>) {
    let cap = max_message_bytes.min(MAX_HARD_FRAME_PAYLOAD as usize);
    let (flags, payload) = encode_end_stream_payload(&err.message, &err.details);
    if payload.len() <= cap {
        return (flags, payload);
    }
    // Truncate to a valid UTF-8 prefix without details so we never violate max_message_bytes.
    let mut end = cap.min(err.message.len());
    while end > 0 && !err.message.is_char_boundary(end) {
        end -= 1;
    }
    (0, err.message.as_bytes()[..end].to_vec())
}

pub(super) fn send_unary_reply_slice(
    outbound: &mut OutBuf,
    stream_id: u32,
    max_message_bytes: usize,
    result: Result<&[u8], RpcError>,
) {
    let checked = match result {
        Ok(body) if body.len() > max_message_bytes => Err(RpcError::new(
            StatusCode::ResourceExhausted,
            format!(
                "response size {} exceeds max_message_bytes {max_message_bytes}",
                body.len()
            ),
        )),
        other => other,
    };
    match checked {
        Ok(body) => {
            let hdr = FrameHeader {
                frame_type: FRAME_DATA,
                flags: FLAG_HALF_CLOSE | FLAG_END_STREAM,
                method_id: 0,
                stream_id,
                payload_len: body.len() as u32,
                aux: StatusCode::Ok as u32,
            };
            enqueue_frame_parts(outbound, &hdr, body);
        }
        Err(err) => {
            let (flags, payload) = encode_bounded_end_stream_error(&err, max_message_bytes);
            let hdr = FrameHeader {
                frame_type: FRAME_END_STREAM,
                flags,
                method_id: 0,
                stream_id,
                payload_len: payload.len() as u32,
                aux: err.code as u32,
            };
            enqueue_frame_parts(outbound, &hdr, &payload);
        }
    }
}

/// Check whether `stream_id` collides with an active parked/streaming stream or a
/// reply already staged in the current read chunk (zero mutex locks when `active_streams == 0`).
fn is_duplicate_stream_id(
    shared: &Arc<ServerConnShared>,
    state: &ConnParseState,
    stream_id: u32,
) -> bool {
    if state.staged_stream_ids.contains(&stream_id) {
        return true;
    }
    if shared.active_streams.load(Ordering::Acquire) > 0 {
        let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        return g.streams.contains_key(&stream_id);
    }
    false
}

/// Dispatch one `FRAME_OPEN`.
fn handle_open_frame(
    shared: &Arc<ServerConnShared>,
    handler: &Arc<dyn RpcHandler>,
    hdr: FrameHeader,
    payload: &[u8],
    handler_threads: &mut Vec<JoinHandle<()>>,
    state: &mut ConnParseState,
    saw_durable: &mut bool,
) -> OpenOutcome {
    if hdr.stream_id == 0 {
        return OpenOutcome::Continue;
    }
    if is_duplicate_stream_id(shared, state, hdr.stream_id) {
        return OpenOutcome::ProtocolViolation;
    }

    let max_msg = state.max_message_bytes;
    // SeqCst Dekker pair with `initiate_graceful_drain`: publish `last_accepted_stream_id`
    // BEFORE reading `draining` so no stream > `GOAWAY.aux` can ever execute.
    let refused_by_goaway = if !shared.draining.load(Ordering::Acquire) {
        shared
            .last_accepted_stream_id
            .fetch_max(hdr.stream_id, Ordering::SeqCst);
        if shared.draining.load(Ordering::SeqCst) {
            let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.draining && hdr.stream_id > g.last_accepted_stream_id
        } else {
            false
        }
    } else {
        let g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.draining && hdr.stream_id > g.last_accepted_stream_id
    };

    if refused_by_goaway {
        state.staged_stream_ids.insert(hdr.stream_id);
        state.staged.push(StagedUnaryReply {
            stream_id: hdr.stream_id,
            durable: false,
            result: Err(RpcError::new(
                StatusCode::Unavailable,
                "server is draining (GOAWAY)",
            )),
        });
        return OpenOutcome::Continue;
    }

    let deadline_ms = hdr.aux;
    if deadline_ms == 0 {
        state.staged_stream_ids.insert(hdr.stream_id);
        state.staged.push(StagedUnaryReply {
            stream_id: hdr.stream_id,
            durable: false,
            result: Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                "call deadline already expired",
            )),
        });
        return OpenOutcome::Continue;
    }

    let deadline_at = Instant::now() + Duration::from_millis(u64::from(deadline_ms));
    let is_streaming = handler.is_streaming(hdr.method_id);

    // Zero-copy, zero-lock, zero-per-call-alloc inline fast path for unary
    // `FLAG_NO_META | FLAG_HALF_CLOSE` calls (with optional non-spawning lazy parking).
    if !is_streaming
        && (hdr.flags & (FLAG_HALF_CLOSE | FLAG_NO_META)) == (FLAG_HALF_CLOSE | FLAG_NO_META)
    {
        let ctx = RequestContext {
            method_id: hdr.method_id,
            stream_id: hdr.stream_id,
            flags: hdr.flags,
            deadline_at,
            auth_token: None,
            metadata: Vec::new(),
        };
        let responder = LazyResponder::new(shared, hdr.stream_id, max_msg, deadline_at);
        let start = state.reply_slab.len();
        let res = handler.handle_unary_async(&ctx, payload, &mut state.reply_slab, &responder);
        return if record_inline_unary_outcome(&ctx, res, &responder, start, state) {
            OpenOutcome::Durable
        } else {
            OpenOutcome::Continue
        };
    }

    let meta = match decode_open_payload_with_flags(hdr.flags, payload) {
        Ok(m) => m,
        Err(e) => {
            state.staged_stream_ids.insert(hdr.stream_id);
            state.staged.push(StagedUnaryReply {
                stream_id: hdr.stream_id,
                durable: false,
                result: Err(e),
            });
            return OpenOutcome::Continue;
        }
    };

    let ctx = RequestContext {
        method_id: hdr.method_id,
        stream_id: hdr.stream_id,
        flags: hdr.flags,
        deadline_at,
        auth_token: meta.auth_token,
        metadata: meta.metadata,
    };

    if !is_streaming && (hdr.flags & FLAG_HALF_CLOSE) != 0 {
        let body = meta.inline_body.as_deref().unwrap_or(&[]);
        let responder = LazyResponder::new(shared, hdr.stream_id, max_msg, deadline_at);
        let start = state.reply_slab.len();
        let res = handler.handle_unary_async(&ctx, body, &mut state.reply_slab, &responder);
        return if record_inline_unary_outcome(&ctx, res, &responder, start, state) {
            OpenOutcome::Durable
        } else {
            OpenOutcome::Continue
        };
    }

    // Flush any prior staged unary/durable replies before spawning a streaming or non-inline
    // handler so causal ordering and durable group-commit boundaries are preserved.
    flush_staged_unary_replies(shared, handler, state, saw_durable);

    let cancelled = {
        let mut g = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.draining && hdr.stream_id > g.last_accepted_stream_id {
            let lim = g.max_message_bytes;
            send_unary_reply_slice(
                &mut g.outbound,
                hdr.stream_id,
                lim,
                Err(RpcError::new(
                    StatusCode::Unavailable,
                    "server is draining (GOAWAY)",
                )),
            );
            return OpenOutcome::Continue;
        }
        if hdr.stream_id > g.last_accepted_stream_id {
            g.last_accepted_stream_id = hdr.stream_id;
        }
        if g.streams.contains_key(&hdr.stream_id) {
            return OpenOutcome::ProtocolViolation;
        }
        let peer_win = g.peer_stream_window;
        let mut st = StreamState::new(peer_win);
        if let Some(body) = meta.inline_body {
            st.buffered_recv_bytes += body.len();
            st.recv_queue.push_back(StreamEvent::Data(body));
        }
        if (hdr.flags & FLAG_HALF_CLOSE) != 0 {
            st.recv_queue.push_back(StreamEvent::HalfClose);
        }
        let cancelled = Arc::clone(&st.cancelled);
        g.streams.insert(hdr.stream_id, st);
        g.active_handlers += 1;
        shared
            .active_streams
            .store(g.streams.len(), Ordering::Release);
        cancelled
    };

    let mut stream = ServerStream::new(Arc::clone(shared), hdr.stream_id, deadline_at, cancelled);
    let handler_c = Arc::clone(handler);
    handler_threads.retain(|h| !h.is_finished());
    if let Ok(h) = thread::Builder::new()
        .name(format!("rvrpc-stream-{}", hdr.stream_id))
        .spawn(move || {
            let res = if is_streaming {
                handler_c.handle_stream(&ctx, &mut stream)
            } else {
                // Unary RPC sent without inline HALF_CLOSE: collect request chunks up to max_msg.
                let mut req_buf = Vec::new();
                let mut err: Option<RpcError> = None;
                loop {
                    match stream.recv_next() {
                        Ok(Some(chunk)) => {
                            if req_buf.len().saturating_add(chunk.len()) > max_msg {
                                err = Some(RpcError::new(
                                    StatusCode::ResourceExhausted,
                                    format!(
                                        "accumulated unary request exceeds max_message_bytes {max_msg}"
                                    ),
                                ));
                                break;
                            }
                            req_buf.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                match err {
                    Some(e) => Err(e),
                    None => {
                        let mut reply_buf = Vec::new();
                        match handler_c.handle_unary_into(&ctx, &req_buf, &mut reply_buf) {
                            Ok(()) => {
                                if ctx.is_durable() {
                                    match handler_c.flush_durable_batch() {
                                        Ok(()) => stream.send_data(&reply_buf),
                                        Err(e) => Err(e),
                                    }
                                } else {
                                    stream.send_data(&reply_buf)
                                }
                            }
                            Err(e) => Err(e),
                        }
                    }
                }
            };
            stream.finish_result(res);
        })
    {
        handler_threads.push(h);
    }
    OpenOutcome::Continue
}

fn record_inline_unary_outcome(
    ctx: &RequestContext,
    res: Result<UnaryAction, RpcError>,
    responder: &LazyResponder<'_>,
    start: usize,
    state: &mut ConnParseState,
) -> bool {
    if responder.is_parked() {
        // The parked UnaryResponder owns completing this stream asynchronously.
        state.reply_slab.truncate(start);
        return ctx.is_durable();
    }
    state.staged_stream_ids.insert(ctx.stream_id);
    match res {
        Ok(UnaryAction::Ready) => {
            let end = state.reply_slab.len();
            let reply_len = end - start;
            if reply_len > state.max_message_bytes {
                state.reply_slab.truncate(start);
                state.staged.push(StagedUnaryReply {
                    stream_id: ctx.stream_id,
                    durable: false,
                    result: Err(RpcError::new(
                        StatusCode::ResourceExhausted,
                        format!(
                            "response size {reply_len} exceeds max_message_bytes {}",
                            state.max_message_bytes
                        ),
                    )),
                });
                return false;
            }
            let durable = ctx.is_durable();
            state.staged.push(StagedUnaryReply {
                stream_id: ctx.stream_id,
                durable,
                result: Ok((start, end)),
            });
            durable
        }
        Ok(UnaryAction::Pending) => {
            state.reply_slab.truncate(start);
            state.staged.push(StagedUnaryReply {
                stream_id: ctx.stream_id,
                durable: false,
                result: Err(RpcError::new(
                    StatusCode::Internal,
                    "handler returned UnaryAction::Pending without calling responder.park()",
                )),
            });
            false
        }
        Err(err) => {
            state.reply_slab.truncate(start);
            state.staged.push(StagedUnaryReply {
                stream_id: ctx.stream_id,
                durable: false,
                result: Err(err),
            });
            false
        }
    }
}
