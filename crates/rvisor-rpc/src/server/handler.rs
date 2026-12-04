//! Server configuration, request context, lazy unary parking responders, and [`RpcHandler`] trait.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rustls::ServerConfig;

use super::conn::{ServerConnShared, send_unary_reply_slice};
use super::stream::ServerStream;
use crate::wire::{
    CURRENT_PROTOCOL_VERSION, DEFAULT_CONN_WINDOW, DEFAULT_MAX_MSG_BYTES, DEFAULT_STREAM_WINDOW,
    FLAG_DURABLE, FLAG_STALE_OK, MAX_READ_BYTES_PER_TICK, MIN_PROTOCOL_VERSION, RpcError,
    StatusCode, StreamState,
};

/// Server configuration for [`super::RvrpServer`].
#[derive(Clone)]
pub struct RvrpServerConfig {
    pub listen_addr: String,
    pub min_version: u16,
    pub max_version: u16,
    pub max_message_bytes: u32,
    pub initial_stream_window: u32,
    pub initial_conn_window: u32,
    pub tls: Option<Arc<ServerConfig>>,
    /// Optional cap on concurrent active client connections. When `Some(n)`, inbound
    /// connections beyond `n` are dropped immediately before spawning a connection thread.
    pub max_connections: Option<usize>,
    /// Minimum bytes read per `mio` poll tick before parsing frames. Automatically scales
    /// up to `min(negotiated_max_message_bytes, 4 MiB)` so large batched frames ingest in 1 tick.
    pub max_read_bytes_per_tick: usize,
}

impl Default for RvrpServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:0".to_owned(),
            min_version: MIN_PROTOCOL_VERSION,
            max_version: CURRENT_PROTOCOL_VERSION,
            max_message_bytes: DEFAULT_MAX_MSG_BYTES,
            initial_stream_window: DEFAULT_STREAM_WINDOW,
            initial_conn_window: DEFAULT_CONN_WINDOW,
            tls: None,
            max_connections: None,
            max_read_bytes_per_tick: MAX_READ_BYTES_PER_TICK,
        }
    }
}

/// Per-call request metadata passed to [`RpcHandler`].
#[derive(Clone, Debug)]
pub struct RequestContext {
    pub method_id: u16,
    pub stream_id: u32,
    pub flags: u8,
    pub deadline_at: Instant,
    pub auth_token: Option<String>,
    pub metadata: Vec<(String, String)>,
}

impl RequestContext {
    #[inline]
    pub fn is_durable(&self) -> bool {
        (self.flags & FLAG_DURABLE) != 0
    }

    #[inline]
    pub fn is_stale_ok(&self) -> bool {
        (self.flags & FLAG_STALE_OK) != 0
    }

    pub fn meta(&self, key: &str) -> Option<&str> {
        self.metadata
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

/// Outcome returned by [`RpcHandler::handle_unary_async`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryAction {
    /// Reply bytes written into `reply_out` are ready to send inline (zero thread spawn).
    Ready,
    /// Handler parked the request via [`LazyResponder::park`] and will complete it later.
    Pending,
}

/// Zero-overhead parking handle passed to [`RpcHandler::handle_unary_async`].
///
/// On the 99% hot path where a call completes immediately, the handler simply writes into
/// `reply_out` and returns `Ok(UnaryAction::Ready)` with zero allocation, zero mutex lock,
/// and zero thread spawn. When a long-poll call (`wait_ms > 0` on an empty ring/queue or
/// contended lock) needs to park without blocking the connection event loop, calling
/// [`Self::park`] registers the stream for `CANCEL` / `GOAWAY` tracking and returns a
/// [`UnaryResponder`] that can be resolved from any thread later.
pub struct LazyResponder<'a> {
    shared: &'a Arc<ServerConnShared>,
    stream_id: u32,
    max_message_bytes: usize,
    deadline_at: Instant,
    parked: Cell<bool>,
}

impl<'a> LazyResponder<'a> {
    pub(super) fn new(
        shared: &'a Arc<ServerConnShared>,
        stream_id: u32,
        max_message_bytes: usize,
        deadline_at: Instant,
    ) -> Self {
        Self {
            shared,
            stream_id,
            max_message_bytes,
            deadline_at,
            parked: Cell::new(false),
        }
    }

    /// Park this unary RPC asynchronously without spawning a thread.
    pub fn park(&self) -> Result<UnaryResponder, RpcError> {
        if self.parked.get() {
            return Err(RpcError::new(
                StatusCode::Internal,
                "unary call already parked",
            ));
        }
        let cancelled = {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.draining && self.stream_id > g.last_accepted_stream_id {
                return Err(RpcError::new(
                    StatusCode::Unavailable,
                    "server is draining (GOAWAY)",
                ));
            }
            if g.streams.contains_key(&self.stream_id) {
                return Err(RpcError::new(
                    StatusCode::InvalidArgument,
                    format!("duplicate active stream_id {}", self.stream_id),
                ));
            }
            let st = StreamState::new(g.peer_stream_window);
            let cancelled = Arc::clone(&st.cancelled);
            g.streams.insert(self.stream_id, st);
            g.active_handlers += 1;
            self.shared
                .active_streams
                .store(g.streams.len(), Ordering::Release);
            cancelled
        };
        self.parked.set(true);
        Ok(UnaryResponder {
            shared: Arc::clone(self.shared),
            stream_id: self.stream_id,
            max_message_bytes: self.max_message_bytes,
            deadline_at: self.deadline_at,
            cancelled,
            completed: false,
        })
    }

    pub fn is_parked(&self) -> bool {
        self.parked.get()
    }
}

/// Thread-safe completion capability for a parked unary RPC (returned by [`LazyResponder::park`]).
///
/// Resolving via [`Self::finish_ok`] / [`Self::finish_err`] enqueues the single authoritative
/// reply frame, decrements `active_handlers` (allowing graceful `GOAWAY` drain to finish),
/// and wakes the connection's `mio` loop. Dropping without resolving automatically emits
/// [`StatusCode::Internal`] so clients never hang and `active_handlers` never leaks.
pub struct UnaryResponder {
    shared: Arc<ServerConnShared>,
    stream_id: u32,
    max_message_bytes: usize,
    deadline_at: Instant,
    cancelled: Arc<AtomicBool>,
    completed: bool,
}

impl UnaryResponder {
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    pub fn deadline_at(&self) -> Instant {
        self.deadline_at
    }

    pub fn deadline_exceeded(&self) -> bool {
        Instant::now() >= self.deadline_at
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.shared.closed.load(Ordering::Acquire)
    }

    pub fn finish_ok(mut self, body: &[u8]) {
        self.finish_inner(Ok(body));
    }

    pub fn finish_err(mut self, err: RpcError) {
        self.finish_inner(Err(err));
    }

    pub fn finish(mut self, result: Result<&[u8], RpcError>) {
        self.finish_inner(result);
    }

    fn finish_inner(&mut self, result: Result<&[u8], RpcError>) {
        if self.completed {
            return;
        }
        self.completed = true;
        {
            let mut g = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.streams.remove(&self.stream_id);
            g.active_handlers = g.active_handlers.saturating_sub(1);
            self.shared
                .active_streams
                .store(g.streams.len(), Ordering::Release);
            if !self.shared.closed.load(Ordering::Acquire) {
                send_unary_reply_slice(
                    &mut g.outbound,
                    self.stream_id,
                    self.max_message_bytes,
                    result,
                );
            }
        }
        let _ = self.shared.waker.wake();
    }
}

impl Drop for UnaryResponder {
    fn drop(&mut self) {
        if !self.completed {
            self.finish_inner(Err(RpcError::new(
                StatusCode::Internal,
                "parked unary responder dropped without completing",
            )));
        }
    }
}

/// Service handler trait implemented by control-plane, data-plane, and test services.
pub trait RpcHandler: Send + Sync + 'static {
    /// Return `true` if `method_id` uses the bidirectional streaming handler
    /// (`handle_stream`) instead of the inline unary fast path (`handle_unary` /
    /// `handle_unary_into` / `handle_unary_async`).
    fn is_streaming(&self, _method_id: u16) -> bool {
        false
    }

    /// Handle a unary RPC inline on the connection I/O thread (zero thread spawn).
    fn handle_unary(&self, ctx: &RequestContext, req_body: &[u8]) -> Result<Vec<u8>, RpcError>;

    /// Zero-allocation unary variant that writes its response bytes directly into a
    /// connection-reused `reply_out` buffer. Defaults to calling [`Self::handle_unary`].
    fn handle_unary_into(
        &self,
        ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
    ) -> Result<(), RpcError> {
        let bytes = self.handle_unary(ctx, req_body)?;
        reply_out.extend_from_slice(&bytes);
        Ok(())
    }

    /// Non-spawning lazy-parking unary hook for services with runtime-conditional
    /// long-poll waits (e.g., `RingFetch`, `QueueGet`, `LockAcquire`, `FutureAwait`).
    ///
    /// Hot calls write into `reply_out` and return `Ok(UnaryAction::Ready)` inline with
    /// zero allocation and zero thread spawn. Calls that must wait call `responder.park()?`
    /// and return `Ok(UnaryAction::Pending)`. Defaults to [`Self::handle_unary_into`].
    fn handle_unary_async(
        &self,
        ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
        _responder: &LazyResponder<'_>,
    ) -> Result<UnaryAction, RpcError> {
        self.handle_unary_into(ctx, req_body, reply_out)?;
        Ok(UnaryAction::Ready)
    }

    /// End-of-read-chunk durability hook for pipelined `FLAG_DURABLE` bursts.
    ///
    /// Called on the connection thread, once per chunk segment (below), before the
    /// segment's buffered unary replies are sent, whenever at least one inline unary call
    /// in it carried `FLAG_DURABLE` and either returned `Ok(UnaryAction::Ready)` or was
    /// parked with [`LazyResponder::park`]. Services such as `rvisor-infra-data` can
    /// coalesce N durable appends from one read chunk into a single group-commit `fdatasync`.
    ///
    /// A handler that must commit before it can build a reply parks its durable calls,
    /// commits them here and finishes their [`UnaryResponder`]s before returning. Those
    /// replies are sent in the order they were finished, ahead of the segment's `Ready`
    /// replies, with no hop to another thread. Per-connection state can live in a
    /// `thread_local!`: every inline call and this hook run on the connection's own thread.
    ///
    /// A chunk is cut into segments, and the hook run, when the buffered replies reach the
    /// reply-buffer cap and before a `PING(ACK)`, an oversize-frame error, a streaming or
    /// non-inline `OPEN` and a connection-closing protocol error, so nothing overtakes the
    /// replies of the calls before it.
    ///
    /// Returning `Err(e)` turns the segment's `Ready` `FLAG_DURABLE` `Ok` replies into
    /// `Err(e)`. Parked calls are not touched: their responders belong to the handler.
    ///
    /// A `FLAG_DURABLE` unary call whose `OPEN` lacks `FLAG_HALF_CLOSE` is not inline: it
    /// runs on its own thread, which calls this hook once after `handle_unary_into`.
    fn flush_durable_batch(&self) -> Result<(), RpcError> {
        Ok(())
    }

    /// Handle a streaming RPC on its own handler thread.
    fn handle_stream(
        &self,
        ctx: &RequestContext,
        stream: &mut ServerStream,
    ) -> Result<(), RpcError> {
        let _ = stream;
        Err(RpcError::new(
            StatusCode::Unimplemented,
            format!("streaming method {} not implemented", ctx.method_id),
        ))
    }
}
