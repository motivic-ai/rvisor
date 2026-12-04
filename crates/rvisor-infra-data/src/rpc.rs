//! [`DataService`] behind `rvisor_rpc::RvrpServer` (`RVRP` v2, method `0x1000 | opcode`).
//! Not served by the binary yet: see `BENCHMARKS.md` (`RVDT` v1 vs `RVRP` v2).
//!
//! Hot calls run inline on the connection's event loop. Burst-eligible writes flagged
//! `FLAG_DURABLE` on the wire are parked on the connection thread and committed together in
//! `flush_durable_batch` at the end of their read chunk, sharing one group-commit wait
//! (`DataService::dispatch_durable_burst`); any other call commits them first. Other calls that
//! may block (long-poll, lock, future, catalog, `durable_default` writes) are parked and run in
//! arrival order on one worker thread per connection; once anything is queued, later calls
//! queue behind it so a connection still executes its requests in order.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use rvisor_rpc::{
    DATA_METHOD_BASE, FLAG_DURABLE as RPC_FLAG_DURABLE, FLAG_STALE_OK as RPC_FLAG_STALE_OK,
    LazyResponder, RequestContext, RpcError, RpcHandler, RvrpServer, RvrpServerConfig,
    StatusCode as RpcStatus, UnaryAction, UnaryResponder,
};

use crate::auth::Caller;
use crate::error::{DataError, StatusCode};
use crate::proto::{
    BinWriter, FLAG_DURABLE, FLAG_STALE_OK, FrameHeader, MAX_DATA_FRAME_LEN, Opcode,
    decode_error_payload, encode_error_payload,
};
use crate::ring::{AsyncRingWaiter, RingWaiterHandle};
use crate::server::{BoundAddress, ListenEndpoint, spawn_reaper_thread};
use crate::service::{BufferedBurstFrame, DataService, TryRingFetch};

const MAX_BURST_FRAMES: usize = 64;
const MAX_BURST_BYTES: usize = 4 * 1024 * 1024;
const MAX_RETAINED_BUF: usize = 1024 * 1024;

/// `RVRP` method id for a data opcode.
#[inline]
pub const fn method_id(opcode: Opcode) -> u16 {
    DATA_METHOD_BASE | opcode as u16
}

#[inline]
fn opcode_of(method_id: u16) -> Option<Opcode> {
    if method_id & 0xF000 != DATA_METHOD_BASE {
        return None;
    }
    Opcode::from_u16(method_id & 0x0FFF)
}

/// `RVRP` header flags for data flags (`FLAG_DURABLE`, `FLAG_STALE_OK`).
#[inline]
pub const fn rpc_flags(data_flags: u16) -> u8 {
    let mut f = 0;
    if data_flags & FLAG_DURABLE != 0 {
        f |= RPC_FLAG_DURABLE;
    }
    if data_flags & FLAG_STALE_OK != 0 {
        f |= RPC_FLAG_STALE_OK;
    }
    f
}

#[inline]
const fn data_flags(rpc_flags: u8) -> u16 {
    let mut f = 0;
    if rpc_flags & RPC_FLAG_DURABLE != 0 {
        f |= FLAG_DURABLE;
    }
    if rpc_flags & RPC_FLAG_STALE_OK != 0 {
        f |= FLAG_STALE_OK;
    }
    f
}

/// `RVRP` status for a data status.
pub const fn rpc_status(code: StatusCode) -> RpcStatus {
    match code {
        StatusCode::Ok => RpcStatus::Ok,
        StatusCode::InvalidFrame | StatusCode::InvalidArgument => RpcStatus::InvalidArgument,
        StatusCode::NotFound => RpcStatus::NotFound,
        StatusCode::KindMismatch => RpcStatus::KindMismatch,
        StatusCode::AlreadyExists => RpcStatus::AlreadyExists,
        StatusCode::RingLagged => RpcStatus::RingLagged,
        StatusCode::LockContended => RpcStatus::LockContended,
        StatusCode::LockExpired => RpcStatus::LockExpired,
        StatusCode::LockTaken => RpcStatus::LockTaken,
        StatusCode::LockNotHeld => RpcStatus::LockNotHeld,
        StatusCode::FutureAlreadyResolved => RpcStatus::FutureAlreadyResolved,
        StatusCode::Unauthorized => RpcStatus::PermissionDenied,
        StatusCode::CasMismatch => RpcStatus::CasMismatch,
        StatusCode::BoundViolated => RpcStatus::BoundViolated,
        StatusCode::TxConflict => RpcStatus::TxConflict,
        StatusCode::Timeout => RpcStatus::DeadlineExceeded,
        StatusCode::Cancelled => RpcStatus::Cancelled,
        StatusCode::NotLeader => RpcStatus::NotLeader,
        StatusCode::InternalError => RpcStatus::Internal,
        StatusCode::Draining => RpcStatus::Draining,
        StatusCode::FencingTokenStale => RpcStatus::FailedPrecondition,
    }
}

/// Data error carried as an `RVRP` error: mapped status, display message, and the
/// structured `RVDT` error payload as `details`.
pub fn to_rpc_error(err: &DataError) -> RpcError {
    let mut w = BinWriter::with_capacity(64);
    encode_error_payload(err, &mut w);
    RpcError::with_details(rpc_status(err.status_code()), err.to_string(), w.into_vec())
}

/// Inverse of [`to_rpc_error`]; transport-level `RVRP` errors map onto the nearest data error.
pub fn from_rpc_error(err: RpcError) -> DataError {
    let data = match err.code {
        RpcStatus::InvalidArgument => Some(StatusCode::InvalidArgument),
        RpcStatus::NotFound => Some(StatusCode::NotFound),
        RpcStatus::KindMismatch => Some(StatusCode::KindMismatch),
        RpcStatus::AlreadyExists => Some(StatusCode::AlreadyExists),
        RpcStatus::RingLagged => Some(StatusCode::RingLagged),
        RpcStatus::LockContended => Some(StatusCode::LockContended),
        RpcStatus::LockExpired => Some(StatusCode::LockExpired),
        RpcStatus::LockTaken => Some(StatusCode::LockTaken),
        RpcStatus::LockNotHeld => Some(StatusCode::LockNotHeld),
        RpcStatus::FutureAlreadyResolved => Some(StatusCode::FutureAlreadyResolved),
        RpcStatus::PermissionDenied => Some(StatusCode::Unauthorized),
        RpcStatus::CasMismatch => Some(StatusCode::CasMismatch),
        RpcStatus::BoundViolated => Some(StatusCode::BoundViolated),
        RpcStatus::TxConflict => Some(StatusCode::TxConflict),
        RpcStatus::DeadlineExceeded => Some(StatusCode::Timeout),
        RpcStatus::Cancelled => Some(StatusCode::Cancelled),
        RpcStatus::NotLeader => Some(StatusCode::NotLeader),
        RpcStatus::Internal => Some(StatusCode::InternalError),
        RpcStatus::Draining => Some(StatusCode::Draining),
        RpcStatus::FailedPrecondition => Some(StatusCode::FencingTokenStale),
        _ => None,
    };
    match data {
        Some(code) if !err.details.is_empty() => decode_error_payload(code, &err.details),
        Some(StatusCode::InvalidArgument) => DataError::InvalidArgument(err.message),
        Some(StatusCode::Timeout) => DataError::Timeout(err.message),
        Some(StatusCode::Cancelled) => DataError::Cancelled(err.message),
        Some(StatusCode::Draining) => DataError::Draining(err.message),
        Some(StatusCode::NotFound) => DataError::NotFound(err.message),
        _ => match err.code {
            RpcStatus::Unavailable => DataError::Io(err.message),
            RpcStatus::ResourceExhausted => DataError::InvalidFrame(err.message),
            _ => DataError::InternalError(format!("{:?}: {}", err.code, err.message)),
        },
    }
}

struct Parked {
    opcode: Opcode,
    flags: u16,
    stream_id: u64,
    payload: Vec<u8>,
    responder: UnaryResponder,
}

struct WorkerQueue {
    calls: VecDeque<Parked>,
    closed: bool,
    idle: bool,
}

/// Lightweight ordering gate between direct-parked async `RingFetch` waiters and any
/// subsequent calls on the same connection that must preserve arrival order.
struct AsyncGate {
    pending: AtomicUsize,
    waiter_present: AtomicBool,
    mu: Mutex<()>,
    cv: Condvar,
}

impl AsyncGate {
    fn new() -> Self {
        Self {
            pending: AtomicUsize::new(0),
            waiter_present: AtomicBool::new(false),
            mu: Mutex::new(()),
            cv: Condvar::new(),
        }
    }

    #[inline]
    fn enter(&self) {
        self.pending.fetch_add(1, Ordering::AcqRel);
    }

    #[inline]
    fn leave(&self) {
        if self.pending.fetch_sub(1, Ordering::SeqCst) == 1
            && self.waiter_present.load(Ordering::SeqCst)
        {
            let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            self.cv.notify_all();
        }
    }

    #[inline]
    fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) > 0
    }

    fn wait_empty(&self) {
        if self.pending.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.waiter_present.store(true, Ordering::SeqCst);
        while self.pending.load(Ordering::SeqCst) > 0 {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        self.waiter_present.store(false, Ordering::Release);
    }
}

struct RvrpRingWaiter {
    log: Arc<dyn crate::DataLog>,
    responder: Option<UnaryResponder>,
    gate: Arc<AsyncGate>,
    gate_left: bool,
}

impl RingWaiterHandle for RvrpRingWaiter {
    fn is_cancelled(&self) -> bool {
        self.responder
            .as_ref()
            .is_some_and(UnaryResponder::is_cancelled)
    }

    fn complete(mut self: Box<Self>, res: Result<Vec<u8>, DataError>) {
        if !self.gate_left {
            self.gate_left = true;
            self.gate.leave();
        }
        if let Some(responder) = self.responder.take() {
            let res = self.log.check_state().and(res);
            finish(responder, res.as_deref().map_err(to_rpc_error));
            crate::longpoll_probe::mark_reply_dispatched();
        }
    }
}

impl Drop for RvrpRingWaiter {
    fn drop(&mut self) {
        if !self.gate_left {
            self.gate_left = true;
            self.gate.leave();
        }
    }
}

/// Per-connection FIFO worker for calls that may block.
struct ConnWorker {
    service: Arc<DataService>,
    conn_id: u64,
    async_gate: Arc<AsyncGate>,
    queue: Mutex<WorkerQueue>,
    cv: Condvar,
    pending: AtomicUsize,
    running_stream: AtomicU64,
    stopping: AtomicBool,
}

type WorkerThreads = Arc<Mutex<Vec<JoinHandle<()>>>>;

impl ConnWorker {
    fn spawn(
        service: Arc<DataService>,
        conn_id: u64,
        async_gate: Arc<AsyncGate>,
        threads: &WorkerThreads,
    ) -> Arc<Self> {
        let w = Arc::new(Self {
            service,
            conn_id,
            async_gate,
            queue: Mutex::new(WorkerQueue {
                calls: VecDeque::new(),
                closed: false,
                idle: false,
            }),
            cv: Condvar::new(),
            pending: AtomicUsize::new(0),
            running_stream: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
        });
        let runner = Arc::clone(&w);
        let spawned = thread::Builder::new()
            .name("rvisor-data-rvrp-slow".into())
            .spawn(move || runner.run());
        match spawned {
            Ok(h) => {
                let mut list = threads.lock().unwrap_or_else(|e| e.into_inner());
                list.retain(|h| !h.is_finished());
                list.push(h);
            }
            Err(_) => w.queue.lock().unwrap_or_else(|e| e.into_inner()).closed = true,
        }
        w
    }

    fn push(&self, call: Parked) -> Result<(), Parked> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return Err(call);
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        q.calls.push_back(call);
        let wake = q.idle;
        drop(q);
        if wake {
            self.cv.notify_one();
        }
        Ok(())
    }

    fn close(&self) {
        // Pairs with `run_one`: either it sees `stopping`, or we see its stream and cancel it.
        self.stopping.store(true, Ordering::SeqCst);
        let dropped: Vec<Parked> = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            q.calls.drain(..).collect()
        };
        drop(dropped);
        self.cv.notify_one();
        let sid = self.running_stream.load(Ordering::SeqCst);
        if sid != 0 {
            self.service.cancel_stream_for_conn(self.conn_id, sid);
        }
    }

    fn is_burst_candidate(&self, call: &Parked) -> bool {
        call.payload.len() <= MAX_BURST_BYTES
            && !call.responder.is_cancelled()
            && self
                .service
                .is_durable_burst_candidate(call.opcode, call.flags, &call.payload)
    }

    fn run(self: Arc<Self>) {
        let mut batch: VecDeque<Parked> = VecDeque::new();
        let mut out = BinWriter::with_capacity(64 * 1024);
        let mut frames: Vec<BufferedBurstFrame> = Vec::new();
        let mut responders: Vec<UnaryResponder> = Vec::new();
        let mut results = Vec::new();
        loop {
            {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                while q.calls.is_empty() && !q.closed {
                    q.idle = true;
                    q = self.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                q.idle = false;
                if q.closed {
                    return;
                }
                batch.extend(q.calls.drain(..));
            }
            // A pipelined durable burst may still be arriving from the same read chunk.
            while batch.len() < MAX_BURST_FRAMES
                && batch.back().is_some_and(|c| self.is_burst_candidate(c))
            {
                thread::yield_now();
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                if q.calls.is_empty() {
                    break;
                }
                batch.extend(q.calls.drain(..));
            }
            while let Some(call) = batch.pop_front() {
                self.async_gate.wait_empty();
                if self.stopping.load(Ordering::SeqCst) {
                    call.responder.finish_err(closed_err());
                    continue;
                }
                if self.is_burst_candidate(&call)
                    && batch.front().is_some_and(|c| self.is_burst_candidate(c))
                {
                    let mut bytes = call.payload.len();
                    push_burst(call, &mut frames, &mut responders);
                    while frames.len() < MAX_BURST_FRAMES
                        && let Some(next) = batch.front()
                        && bytes + next.payload.len() <= MAX_BURST_BYTES
                        && self.is_burst_candidate(next)
                    {
                        let next = batch.pop_front().expect("front checked");
                        bytes += next.payload.len();
                        push_burst(next, &mut frames, &mut responders);
                    }
                    let n = frames.len();
                    self.service.dispatch_durable_burst(
                        self.conn_id,
                        Caller::None,
                        &mut frames,
                        &mut results,
                    );
                    self.pending.fetch_sub(n, Ordering::AcqRel);
                    for (responder, (_, res)) in responders.drain(..).zip(results.drain(..)) {
                        finish(responder, res.as_deref().map_err(to_rpc_error));
                    }
                    continue;
                }
                self.run_one(call, &mut out);
            }
        }
    }

    /// Runs `call` and counts it off `pending` before replying, so a call the peer sends
    /// after seeing the reply never finds it still queued.
    fn run_one(&self, call: Parked, out: &mut BinWriter) {
        if call.responder.is_cancelled() {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            call.responder
                .finish_err(RpcError::new(RpcStatus::Cancelled, "cancelled by peer"));
            return;
        }
        self.running_stream.store(call.stream_id, Ordering::SeqCst);
        if self.stopping.load(Ordering::SeqCst) {
            self.running_stream.store(0, Ordering::SeqCst);
            self.pending.fetch_sub(1, Ordering::AcqRel);
            call.responder.finish_err(closed_err());
            return;
        }
        let is_fetch = call.opcode == Opcode::RingFetch;
        if is_fetch {
            crate::longpoll_probe::mark_fetch_enter();
        }
        let (res, _) = self.service.dispatch_frame_for_conn(
            self.conn_id,
            call.opcode,
            call.flags,
            call.stream_id,
            call.payload,
            out,
        );
        if is_fetch {
            crate::longpoll_probe::mark_fetch_encoded();
        }
        self.running_stream.store(0, Ordering::SeqCst);
        self.pending.fetch_sub(1, Ordering::AcqRel);
        finish(
            call.responder,
            res.map(|()| out.as_slice()).map_err(|e| to_rpc_error(&e)),
        );
        if is_fetch {
            crate::longpoll_probe::mark_reply_dispatched();
        }
        if out.as_slice().len() > MAX_RETAINED_BUF {
            *out = BinWriter::with_capacity(64 * 1024);
        }
    }
}

fn closed_err() -> RpcError {
    RpcError::new(RpcStatus::Cancelled, "connection closed")
}

fn push_burst(
    c: Parked,
    frames: &mut Vec<BufferedBurstFrame>,
    responders: &mut Vec<UnaryResponder>,
) {
    frames.push(BufferedBurstFrame {
        hdr: FrameHeader::request(c.opcode, c.flags, c.stream_id, 0),
        payload: c.payload,
    });
    responders.push(c.responder);
}

fn finish(responder: UnaryResponder, res: Result<&[u8], RpcError>) {
    match res {
        Ok(body) if body.len() > MAX_DATA_FRAME_LEN as usize => {
            responder.finish_err(to_rpc_error(&DataError::InvalidFrame(format!(
                "response payload length {} exceeds max {MAX_DATA_FRAME_LEN}",
                body.len()
            ))));
        }
        other => responder.finish(other),
    }
}

struct ConnLocal {
    conn_id: u64,
    service: Arc<DataService>,
    out: BinWriter,
    req: Vec<u8>,
    async_gate: Arc<AsyncGate>,
    worker: Option<Arc<ConnWorker>>,
    burst: Vec<Parked>,
    burst_bytes: usize,
    frames: Vec<BufferedBurstFrame>,
    responders: Vec<UnaryResponder>,
    results: Vec<(FrameHeader, Result<Vec<u8>, DataError>)>,
}

impl ConnLocal {
    /// Commit the durable writes parked on this connection thread with one group-commit
    /// wait and finish their responders, in arrival order.
    fn commit_burst(&mut self, service: &DataService) {
        if self.burst.is_empty() {
            return;
        }
        self.burst_bytes = 0;
        for call in self.burst.drain(..) {
            if call.responder.is_cancelled() {
                call.responder
                    .finish_err(RpcError::new(RpcStatus::Cancelled, "cancelled by peer"));
            } else {
                push_burst(call, &mut self.frames, &mut self.responders);
            }
        }
        if self.frames.len() == 1 {
            let f = self.frames.pop().expect("length checked");
            let responder = self.responders.pop().expect("one per frame");
            let (res, _) = service.dispatch_frame_for_conn(
                self.conn_id,
                f.hdr.opcode,
                f.hdr.flags,
                f.hdr.stream_id,
                f.payload,
                &mut self.out,
            );
            finish(
                responder,
                res.map(|()| self.out.as_slice())
                    .map_err(|e| to_rpc_error(&e)),
            );
            return;
        }
        service.dispatch_durable_burst(
            self.conn_id,
            Caller::None,
            &mut self.frames,
            &mut self.results,
        );
        for (responder, (_, res)) in self.responders.drain(..).zip(self.results.drain(..)) {
            finish(responder, res.as_deref().map_err(to_rpc_error));
        }
    }
}

impl Drop for ConnLocal {
    fn drop(&mut self) {
        if self.async_gate.is_pending() {
            self.service.cancel_async_waiters_for_conn(self.conn_id);
        }
        if let Some(w) = self.worker.take() {
            w.close();
        }
    }
}

thread_local! {
    static CONN: RefCell<Option<ConnLocal>> = const { RefCell::new(None) };
}

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1 << 32);

/// [`RpcHandler`] exposing a [`DataService`] over `RVRP` v2.
///
/// Carries no peer identity (`Caller::None`) and applies no mTLS role rules on reserved
/// namespaces, so it must not be served on a listener that tenants or workers can reach.
pub struct DataRpcHandler {
    service: Arc<DataService>,
    durable_on_worker: bool,
    inline_ring_fetch: bool,
    worker_ring_fetch: bool,
    workers: WorkerThreads,
}

impl DataRpcHandler {
    /// Finish local recovery on `service` and wrap it in an `RVRP` v2 handler.
    pub fn new(service: Arc<DataService>) -> Result<Self, DataError> {
        service.start_serving()?;
        Ok(Self {
            service,
            durable_on_worker: false,
            inline_ring_fetch: false,
            worker_ring_fetch: false,
            workers: Arc::default(),
        })
    }

    // Bench-only knobs for `benches/rvrp.rs`; not for a served handler.

    /// Park wire-durable burst writes on the connection worker, as before the flush hook,
    /// instead of committing them in `flush_durable_batch`.
    #[doc(hidden)]
    pub fn durable_on_worker(mut self, on: bool) -> Self {
        self.durable_on_worker = on;
        self
    }

    /// Run `RingFetch` (including its long-poll wait) inline on the event loop, blocking the
    /// connection until it returns, instead of parking it. A `CancelStream` on the same
    /// connection cannot reach a fetch run this way.
    #[doc(hidden)]
    pub fn inline_ring_fetch(mut self, on: bool) -> Self {
        self.inline_ring_fetch = on;
        self
    }

    /// Park `RingFetch` on the per-connection `ConnWorker` thread (pre-optimization path)
    /// instead of registering a direct [`AsyncRingWaiter`] on the [`RingObject`].
    #[doc(hidden)]
    pub fn worker_ring_fetch(mut self, on: bool) -> Self {
        self.worker_ring_fetch = on;
        self
    }

    fn parks(&self, opcode: Opcode, flags: u16, body: &[u8]) -> bool {
        self.service.may_block_or_slow_op(opcode, flags, body)
            && !(self.inline_ring_fetch && opcode == Opcode::RingFetch)
    }

    fn joins_burst(&self, opcode: Opcode, flags: u16, body: &[u8]) -> bool {
        !self.durable_on_worker
            && flags & FLAG_DURABLE != 0
            && body.len() <= MAX_BURST_BYTES
            && self.service.is_durable_burst_candidate(opcode, flags, body)
    }

    fn call(
        &self,
        ctx: &RequestContext,
        body: &[u8],
        reply_out: &mut Vec<u8>,
        responder: Option<&LazyResponder<'_>>,
    ) -> Result<UnaryAction, RpcError> {
        // `RvrpServer` runs a unary call opened without `FLAG_HALF_CLOSE` on its own thread,
        // outside this connection's state and order; data calls must be one `OPEN` frame.
        let Some(responder) = responder else {
            return Err(RpcError::new(
                RpcStatus::InvalidArgument,
                "data calls must be a single OPEN frame with FLAG_HALF_CLOSE",
            ));
        };
        let opcode = opcode_of(ctx.method_id).ok_or_else(|| {
            RpcError::new(
                RpcStatus::Unimplemented,
                format!("unknown data method 0x{:04x}", ctx.method_id),
            )
        })?;
        let flags = data_flags(ctx.flags);
        let stream_id = u64::from(ctx.stream_id);
        CONN.with(|cell| {
            let mut slot = cell.borrow_mut();
            let conn = slot.get_or_insert_with(|| ConnLocal {
                conn_id: NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed),
                service: Arc::clone(&self.service),
                out: BinWriter::with_capacity(64 * 1024),
                req: Vec::with_capacity(64 * 1024),
                async_gate: Arc::new(AsyncGate::new()),
                worker: None,
                burst: Vec::new(),
                burst_bytes: 0,
                frames: Vec::new(),
                responders: Vec::new(),
                results: Vec::new(),
            });
            let always_inline = matches!(opcode, Opcode::Ping | Opcode::CancelStream);
            let queued = conn.async_gate.is_pending()
                || conn
                    .worker
                    .as_ref()
                    .is_some_and(|w| w.pending.load(Ordering::Acquire) > 0);
            // Wire-durable writes wait here for `flush_durable_batch`, which `RvrpServer` runs
            // once their read chunk is parsed; the wire flag is what makes it run.
            if !always_inline && !queued && self.joins_burst(opcode, flags, body) {
                if conn.burst.len() == MAX_BURST_FRAMES
                    || conn.burst_bytes + body.len() > MAX_BURST_BYTES
                {
                    conn.commit_burst(&self.service);
                }
                let responder = responder.park()?;
                conn.burst_bytes += body.len();
                conn.burst.push(Parked {
                    opcode,
                    flags,
                    stream_id,
                    payload: body.to_vec(),
                    responder,
                });
                return Ok(UnaryAction::Pending);
            }
            if !always_inline {
                conn.commit_burst(&self.service);
            }
            // Direct zero-worker RingFetch fast path: returns Ready inline if entries are
            // already available, or parks an AsyncRingWaiter directly on the RingObject so
            // RingAppend completes the UnaryResponder without a ConnWorker thread hop.
            if !always_inline
                && !queued
                && opcode == Opcode::RingFetch
                && !self.inline_ring_fetch
                && !self.worker_ring_fetch
            {
                crate::longpoll_probe::mark_fetch_enter();
                let conn_id = conn.conn_id;
                let gate = Arc::clone(&conn.async_gate);
                match self.service.try_ring_fetch_or_park(
                    Caller::None,
                    flags,
                    body,
                    &mut conn.out,
                    |reader_id, from_seq, start_seq, item_limit, byte_budget, deadline, spiller| {
                        let parked_resp = responder.park()?;
                        gate.enter();
                        Ok::<AsyncRingWaiter, RpcError>(AsyncRingWaiter {
                            conn_id,
                            stream_id,
                            reader_id,
                            from_seq,
                            start_seq,
                            item_limit,
                            byte_budget,
                            deadline,
                            spiller,
                            handle: Box::new(RvrpRingWaiter {
                                log: Arc::clone(self.service.log()),
                                responder: Some(parked_resp),
                                gate,
                                gate_left: false,
                            }),
                        })
                    },
                )? {
                    Ok(TryRingFetch::Ready) => {
                        crate::longpoll_probe::mark_fetch_encoded();
                        reply_out.extend_from_slice(conn.out.as_slice());
                        crate::longpoll_probe::mark_reply_dispatched();
                        if conn.out.as_slice().len() > MAX_RETAINED_BUF {
                            conn.out = BinWriter::with_capacity(64 * 1024);
                        }
                        return Ok(UnaryAction::Ready);
                    }
                    Ok(TryRingFetch::Parked) => return Ok(UnaryAction::Pending),
                    Ok(TryRingFetch::FallbackToWorker) => {}
                    Err(e) => return Err(to_rpc_error(&e)),
                }
            }
            if !always_inline && (queued || self.parks(opcode, flags, body)) {
                let worker = conn.worker.get_or_insert_with(|| {
                    ConnWorker::spawn(
                        Arc::clone(&self.service),
                        conn.conn_id,
                        Arc::clone(&conn.async_gate),
                        &self.workers,
                    )
                });
                let parked = Parked {
                    opcode,
                    flags,
                    stream_id,
                    payload: body.to_vec(),
                    responder: responder.park()?,
                };
                return match worker.push(parked) {
                    Ok(()) => Ok(UnaryAction::Pending),
                    Err(p) => {
                        p.responder.finish_err(RpcError::new(
                            RpcStatus::Unavailable,
                            "connection worker closed",
                        ));
                        Ok(UnaryAction::Pending)
                    }
                };
            }
            let is_fetch = opcode == Opcode::RingFetch;
            if is_fetch {
                crate::longpoll_probe::mark_fetch_enter();
            }
            conn.req.clear();
            conn.req.extend_from_slice(body);
            let req = std::mem::take(&mut conn.req);
            let (res, recycled) = self.service.dispatch_frame_for_conn(
                conn.conn_id,
                opcode,
                flags,
                stream_id,
                req,
                &mut conn.out,
            );
            if is_fetch {
                crate::longpoll_probe::mark_fetch_encoded();
            }
            conn.req = if recycled.capacity() > MAX_RETAINED_BUF {
                Vec::with_capacity(64 * 1024)
            } else {
                recycled
            };
            res.map_err(|e| to_rpc_error(&e))?;
            reply_out.extend_from_slice(conn.out.as_slice());
            if is_fetch {
                crate::longpoll_probe::mark_reply_dispatched();
            }
            if conn.out.as_slice().len() > MAX_RETAINED_BUF {
                conn.out = BinWriter::with_capacity(64 * 1024);
            }
            Ok(UnaryAction::Ready)
        })
    }
}

impl RpcHandler for DataRpcHandler {
    fn handle_unary(&self, ctx: &RequestContext, req_body: &[u8]) -> Result<Vec<u8>, RpcError> {
        let mut out = Vec::new();
        self.call(ctx, req_body, &mut out, None)?;
        Ok(out)
    }

    fn handle_unary_into(
        &self,
        ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
    ) -> Result<(), RpcError> {
        self.call(ctx, req_body, reply_out, None).map(|_| ())
    }

    fn handle_unary_async(
        &self,
        ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
        responder: &LazyResponder<'_>,
    ) -> Result<UnaryAction, RpcError> {
        self.call(ctx, req_body, reply_out, Some(responder))
    }

    fn flush_durable_batch(&self) -> Result<(), RpcError> {
        CONN.with(|cell| {
            if let Some(conn) = cell.borrow_mut().as_mut() {
                conn.commit_burst(&self.service);
            }
        });
        Ok(())
    }
}

/// Running `RVRP` data server: [`RvrpServer`] + [`DataRpcHandler`] + background reaper.
pub struct DataRpcServer {
    server: RvrpServer,
    service: Arc<DataService>,
    bound: BoundAddress,
    stop: Arc<AtomicBool>,
    reaper: Option<JoinHandle<()>>,
    workers: WorkerThreads,
}

impl DataRpcServer {
    /// Bind `endpoint` and start serving `service`.
    pub fn start(
        endpoint: ListenEndpoint,
        handler: DataRpcHandler,
        max_connections: usize,
    ) -> Result<Self, DataError> {
        let service = Arc::clone(&handler.service);
        service.start_serving()?;
        let workers = Arc::clone(&handler.workers);
        let handler: Arc<dyn RpcHandler> = Arc::new(handler);
        let mut cfg = RvrpServerConfig {
            max_message_bytes: MAX_DATA_FRAME_LEN,
            max_connections: Some(max_connections.max(1)),
            ..RvrpServerConfig::default()
        };
        let (server, bound) = match endpoint {
            ListenEndpoint::Tcp(addr) => {
                cfg.listen_addr = addr;
                let server = RvrpServer::start(cfg, handler).map_err(DataError::Io)?;
                let bound = BoundAddress::Tcp(server.addr());
                (server, bound)
            }
            #[cfg(unix)]
            ListenEndpoint::Unix(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                if path.exists() {
                    let _ = fs::remove_file(&path);
                }
                let server = RvrpServer::start_unix(&path, cfg, handler).map_err(DataError::Io)?;
                (server, BoundAddress::Unix(path))
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let reaper = spawn_reaper_thread(Arc::clone(&service), Arc::clone(&stop));
        Ok(Self {
            server,
            service,
            bound,
            stop,
            reaper: Some(reaper),
            workers,
        })
    }

    pub fn bound_addr(&self) -> &BoundAddress {
        &self.bound
    }

    pub fn service(&self) -> &Arc<DataService> {
        &self.service
    }

    /// Wake blocked waiters, stop the listener and connections, and join the reaper and
    /// every connection worker, so no thread still holds the service afterwards.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.service.signal_shutdown();
        self.server.shutdown();
        let workers = std::mem::take(&mut *self.workers.lock().unwrap_or_else(|e| e.into_inner()));
        for h in workers {
            let _ = h.join();
        }
        if let Some(h) = self.reaper.take() {
            let _ = h.join();
        }
        self.service.discard_final_applies();
    }
}

impl Drop for DataRpcServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
