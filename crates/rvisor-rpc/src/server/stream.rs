//! Server-side bidirectional stream handle (`ServerStream`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::conn::{ServerConnShared, encode_bounded_end_stream_error};
use crate::wire::{
    FRAME_DATA, FRAME_END_STREAM, FrameHeader, RawFrame, RpcError, StatusCode, StreamEvent,
    enqueue_frame, enqueue_frame_parts, enqueue_window_update,
};

/// Server-side bidirectional stream handle passed to [`super::RpcHandler::handle_stream`].
pub struct ServerStream {
    shared: Arc<ServerConnShared>,
    stream_id: u32,
    deadline_at: Instant,
    cancelled: Arc<AtomicBool>,
    ended: bool,
}

impl ServerStream {
    pub(super) fn new(
        shared: Arc<ServerConnShared>,
        stream_id: u32,
        deadline_at: Instant,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            shared,
            stream_id,
            deadline_at,
            cancelled,
            ended: false,
        }
    }

    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.shared.closed.load(Ordering::Acquire)
    }

    pub fn deadline_exceeded(&self) -> bool {
        Instant::now() >= self.deadline_at
    }

    pub fn deadline_at(&self) -> Instant {
        self.deadline_at
    }

    /// Abruptly drop the underlying TCP connection without sending `END_STREAM`
    /// (for truncation / fault-injection conformance testing).
    pub fn force_drop_connection(&mut self) {
        self.ended = true;
        self.shared.force_drop_tcp.store(true, Ordering::Release);
        let _ = self.shared.waker.wake();
    }

    /// Read next client `DATA` payload or `None` on client `HALF_CLOSE`.
    pub fn recv_next(&mut self) -> Result<Option<Vec<u8>>, RpcError> {
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            // Drain queued stream events BEFORE checking `is_cancelled()` so specific
            // terminal errors (`ResourceExhausted`, `DeadlineExceeded`, etc.) pushed by
            // `parse_server_frames` are surfaced verbatim instead of masked as `Cancelled`.
            let next_ev = g
                .streams
                .get_mut(&self.stream_id)
                .and_then(|s| s.recv_queue.pop_front());
            if let Some(ev) = next_ev {
                match ev {
                    StreamEvent::Data(bytes) => {
                        let len = bytes.len();
                        let mut wake = false;
                        let st_thresh = (g.local_stream_window / 2).max(1);
                        let conn_thresh = (g.local_conn_window / 2).max(1);
                        let mut st_delta = 0u32;
                        if let Some(st) = g.streams.get_mut(&self.stream_id) {
                            st.buffered_recv_bytes = st.buffered_recv_bytes.saturating_sub(len);
                            st.recv_unacked = st.recv_unacked.saturating_add(len);
                            if st.recv_unacked >= st_thresh {
                                st_delta = st.recv_unacked as u32;
                                st.recv_unacked = 0;
                            }
                        }
                        if st_delta > 0 {
                            enqueue_window_update(&mut g.outbound, self.stream_id, st_delta);
                            wake = true;
                        }
                        g.conn_recv_unacked = g.conn_recv_unacked.saturating_add(len);
                        if g.conn_recv_unacked >= conn_thresh {
                            let c_delta = g.conn_recv_unacked as u32;
                            g.conn_recv_unacked = 0;
                            enqueue_window_update(&mut g.outbound, 0, c_delta);
                            wake = true;
                        }
                        drop(g);
                        if wake {
                            let _ = self.shared.waker.wake();
                        }
                        return Ok(Some(bytes));
                    }
                    StreamEvent::DataAndEndOk(bytes) => return Ok(Some(bytes)),
                    StreamEvent::HalfClose => return Ok(None),
                    StreamEvent::EndStream(c, m, d) => return Err(RpcError::with_details(c, m, d)),
                    StreamEvent::TransportError(m) => {
                        return Err(RpcError::new(StatusCode::Unavailable, m));
                    }
                }
            }
            if self.is_cancelled() {
                return Err(RpcError::new(StatusCode::Cancelled, "cancelled by client"));
            }
            let now = Instant::now();
            if now >= self.deadline_at {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "server deadline exceeded",
                ));
            }
            let (ng, _) = self
                .shared
                .cv
                .wait_timeout(
                    g,
                    self.deadline_at
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(20)),
                )
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
    }

    /// Send one response chunk respecting BOTH per-stream and per-connection flow control.
    pub fn send_data(&mut self, data: &[u8]) -> Result<(), RpcError> {
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if data.len() > g.max_message_bytes {
            return Err(RpcError::new(
                StatusCode::ResourceExhausted,
                "server response exceeds max_message_bytes",
            ));
        }
        loop {
            if self.is_cancelled() {
                return Err(RpcError::new(StatusCode::Cancelled, "cancelled by client"));
            }
            let st_win = g
                .streams
                .get(&self.stream_id)
                .map(|s| s.send_window)
                .unwrap_or(0);
            if st_win >= data.len() && g.conn_send_window >= data.len() {
                if let Some(st) = g.streams.get_mut(&self.stream_id) {
                    st.send_window -= data.len();
                }
                g.conn_send_window -= data.len();
                break;
            }
            let now = Instant::now();
            if now >= self.deadline_at {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "deadline exceeded waiting for client flow-control window",
                ));
            }
            let (ng, _) = self
                .shared
                .cv
                .wait_timeout(
                    g,
                    self.deadline_at
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(20)),
                )
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
        let f = RawFrame {
            header: FrameHeader {
                frame_type: FRAME_DATA,
                flags: 0,
                method_id: 0,
                stream_id: self.stream_id,
                payload_len: data.len() as u32,
                aux: 0,
            },
            payload: data.to_vec(),
        };
        enqueue_frame(&mut g.outbound, &f);
        drop(g);
        let _ = self.shared.waker.wake();
        Ok(())
    }

    pub(super) fn finish_result(&mut self, res: Result<(), RpcError>) {
        if self.ended {
            return;
        }
        self.ended = true;
        let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let max_msg = g.max_message_bytes;
        let (code, flags, payload) = match res {
            Ok(()) => (StatusCode::Ok, 0u8, Vec::new()),
            Err(err) => {
                let (f, p) = encode_bounded_end_stream_error(&err, max_msg);
                (err.code, f, p)
            }
        };
        let hdr = FrameHeader {
            frame_type: FRAME_END_STREAM,
            flags,
            method_id: 0,
            stream_id: self.stream_id,
            payload_len: payload.len() as u32,
            aux: code as u32,
        };
        enqueue_frame_parts(&mut g.outbound, &hdr, &payload);
        g.streams.remove(&self.stream_id);
        g.active_handlers = g.active_handlers.saturating_sub(1);
        self.shared
            .active_streams
            .store(g.streams.len(), Ordering::Release);
        self.shared.cv.notify_all();
        drop(g);
        let _ = self.shared.waker.wake();
    }
}

impl Drop for ServerStream {
    fn drop(&mut self) {
        if !self.ended {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.streams.remove(&self.stream_id);
            g.active_handlers = g.active_handlers.saturating_sub(1);
            self.shared
                .active_streams
                .store(g.streams.len(), Ordering::Release);
            self.shared.cv.notify_all();
        }
    }
}
