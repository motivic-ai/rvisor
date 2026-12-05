//! Managed background guest exec sessions with incremental output rings and live streaming.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_sys::TaskExit;
use rvisor_kernel_table::Handle;
use rvisor_protocol::RuntimeExec;

use crate::exec::output_ring::OutputRing;
use crate::exec::types::{
    ExecError, ExecId, ExecOutputSlice, ExecOutputStream, ExecStartOptions, ExecState, ExecStatus,
    ExecStreamEvent,
};
use crate::exec::{GuestExecutor, KILL_REAP_WAIT, READ_BATCH};

/// Maximum number of concurrently running managed exec sessions per sandbox.
pub const MAX_ACTIVE_EXECS: usize = 32;

/// Maximum number of completed exec sessions retained for post-exit `poll`/`output` queries.
pub const MAX_RETAINED_COMPLETED: usize = 128;

/// Bounded per-subscriber channel capacity before slow subscribers are marked truncated.
const SUBSCRIBER_CHANNEL_CAPACITY: usize = 512;

/// Chunk size used when replaying buffered ring bytes to a newly attached stream subscriber.
const REPLAY_CHUNK_BYTES: usize = READ_BATCH;

struct StreamSubscriber {
    tx: mpsc::SyncSender<ExecStreamEvent>,
    stdout_lagged_until: Option<u64>,
    stderr_lagged_until: Option<u64>,
}

impl StreamSubscriber {
    fn new(tx: mpsc::SyncSender<ExecStreamEvent>) -> Self {
        Self {
            tx,
            stdout_lagged_until: None,
            stderr_lagged_until: None,
        }
    }

    fn lag_slot(&mut self, stream: ExecOutputStream) -> &mut Option<u64> {
        match stream {
            ExecOutputStream::Stdout => &mut self.stdout_lagged_until,
            ExecOutputStream::Stderr => &mut self.stderr_lagged_until,
        }
    }

    fn deliver_chunk(&mut self, stream: ExecOutputStream, offset: u64, data: &[u8]) -> bool {
        let end_offset = offset.saturating_add(data.len() as u64);
        if let Some(dropped_until) = *self.lag_slot(stream) {
            match self.tx.try_send(ExecStreamEvent::Truncated {
                stream,
                dropped_until,
            }) {
                Ok(()) => *self.lag_slot(stream) = None,
                Err(mpsc::TrySendError::Full(_)) => {
                    *self.lag_slot(stream) = Some(end_offset);
                    return true;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        match self.tx.try_send(ExecStreamEvent::Chunk {
            stream,
            offset,
            data: data.to_vec(),
        }) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                *self.lag_slot(stream) = Some(end_offset);
                true
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    }

    fn deliver_terminal(mut self, event: ExecStreamEvent) {
        if let Some(dropped_until) = self.stdout_lagged_until.take() {
            let _ = self.tx.try_send(ExecStreamEvent::Truncated {
                stream: ExecOutputStream::Stdout,
                dropped_until,
            });
        }
        if let Some(dropped_until) = self.stderr_lagged_until.take() {
            let _ = self.tx.try_send(ExecStreamEvent::Truncated {
                stream: ExecOutputStream::Stderr,
                dropped_until,
            });
        }
        let _ = self.tx.try_send(event);
    }
}

struct SessionState {
    id: ExecId,
    state: ExecState,
    group: Option<Handle<ThreadGroup>>,
    stdout: OutputRing,
    stderr: OutputRing,
    done: bool,
    subscribers: Vec<StreamSubscriber>,
}

impl SessionState {
    fn new(id: ExecId, ring_capacity: usize) -> Self {
        Self {
            id,
            state: ExecState::Running { pid: 0 },
            group: None,
            stdout: OutputRing::new(ring_capacity),
            stderr: OutputRing::new(ring_capacity),
            done: false,
            subscribers: Vec::new(),
        }
    }

    fn status(&self) -> ExecStatus {
        ExecStatus {
            id: self.id,
            state: self.state.clone(),
            stdout_bytes: self.stdout.total_written(),
            stderr_bytes: self.stderr.total_written(),
            stdout_dropped_bytes: self.stdout.base_offset(),
            stderr_dropped_bytes: self.stderr.base_offset(),
        }
    }

    fn terminal_event(&self) -> Option<ExecStreamEvent> {
        match &self.state {
            ExecState::Running { .. } => None,
            ExecState::Exited { exit_code, signal } => Some(ExecStreamEvent::Exited {
                exit_code: *exit_code,
                signal: *signal,
            }),
            ExecState::Failed { code, message } => Some(ExecStreamEvent::Failed {
                code: *code,
                message: message.clone(),
            }),
        }
    }

    fn push_chunk(&mut self, stream: ExecOutputStream, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let offset = match stream {
            ExecOutputStream::Stdout => self.stdout.push(data),
            ExecOutputStream::Stderr => self.stderr.push(data),
        };
        self.subscribers
            .retain_mut(|sub| sub.deliver_chunk(stream, offset, data));
    }

    fn finish(&mut self, state: ExecState) {
        if self.done {
            return;
        }
        self.state = state;
        self.group = None;
        self.done = true;
        if let Some(ev) = self.terminal_event() {
            for sub in self.subscribers.drain(..) {
                sub.deliver_terminal(ev.clone());
            }
        } else {
            self.subscribers.clear();
        }
    }
}

pub(crate) struct ExecSession {
    inner: Mutex<SessionState>,
    done_cv: Condvar,
}

impl ExecSession {
    pub(crate) fn new(id: ExecId, ring_capacity: usize) -> Self {
        Self {
            inner: Mutex::new(SessionState::new(id, ring_capacity)),
            done_cv: Condvar::new(),
        }
    }

    pub(crate) fn set_running(&self, pid: u32, group: Handle<ThreadGroup>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.state = ExecState::Running { pid };
        guard.group = Some(group);
    }

    pub(crate) fn push_chunk(&self, stream: ExecOutputStream, data: &[u8]) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_chunk(stream, data);
    }

    pub(crate) fn finish(&self, state: ExecState) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.finish(state);
        drop(guard);
        self.done_cv.notify_all();
    }

    pub(crate) fn status(&self) -> ExecStatus {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.status()
    }

    pub(crate) fn group_if_running(&self) -> Option<Handle<ThreadGroup>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.done { None } else { guard.group }
    }

    pub(crate) fn output(
        &self,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: usize,
    ) -> ExecOutputSlice {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (stdout_off, stdout, stdout_next) = guard.stdout.read_from(stdout_offset, max_bytes);
        let (stderr_off, stderr, stderr_next) = guard.stderr.read_from(stderr_offset, max_bytes);
        ExecOutputSlice {
            stdout,
            stdout_offset: stdout_off,
            stdout_next_offset: stdout_next,
            stderr,
            stderr_offset: stderr_off,
            stderr_next_offset: stderr_next,
            done: guard.done,
        }
    }

    pub(crate) fn wait(&self, timeout: Option<Duration>) -> Result<ExecStatus, ExecError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match timeout {
            None => {
                while !guard.done {
                    guard = self.done_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                Ok(guard.status())
            }
            Some(dur) => {
                let deadline = Instant::now() + dur;
                while !guard.done {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(ExecError::TimedOut);
                    }
                    let (g, res) = self
                        .done_cv
                        .wait_timeout(guard, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = g;
                    if res.timed_out() && !guard.done {
                        return Err(ExecError::TimedOut);
                    }
                }
                Ok(guard.status())
            }
        }
    }

    pub(crate) fn subscribe(
        self: &Arc<Self>,
        from_stdout_offset: u64,
        from_stderr_offset: u64,
    ) -> ExecStreamReceiver {
        self.subscribe_with_capacity(
            from_stdout_offset,
            from_stderr_offset,
            SUBSCRIBER_CHANNEL_CAPACITY,
        )
    }

    pub(crate) fn subscribe_with_capacity(
        self: &Arc<Self>,
        from_stdout_offset: u64,
        from_stderr_offset: u64,
        channel_capacity: usize,
    ) -> ExecStreamReceiver {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut replay = VecDeque::new();
        for (stream, ring, from_off) in [
            (ExecOutputStream::Stdout, &guard.stdout, from_stdout_offset),
            (ExecOutputStream::Stderr, &guard.stderr, from_stderr_offset),
        ] {
            if from_off < ring.base_offset() {
                replay.push_back(ExecStreamEvent::Truncated {
                    stream,
                    dropped_until: ring.base_offset(),
                });
            }
            let mut cursor = from_off.max(ring.base_offset());
            let total = ring.total_written();
            while cursor < total {
                let (actual_start, data, next) = ring.read_from(cursor, REPLAY_CHUNK_BYTES);
                if data.is_empty() {
                    break;
                }
                replay.push_back(ExecStreamEvent::Chunk {
                    stream,
                    offset: actual_start,
                    data,
                });
                cursor = next;
            }
        }
        if guard.done {
            if let Some(ev) = guard.terminal_event() {
                replay.push_back(ev);
            }
            return ExecStreamReceiver {
                replay,
                live: None,
                session: None,
                last_stdout_end: from_stdout_offset.max(guard.stdout.total_written()),
                last_stderr_end: from_stderr_offset.max(guard.stderr.total_written()),
                terminal_seen: false,
            };
        }
        let (tx, rx) = mpsc::sync_channel(channel_capacity.max(1));
        guard.subscribers.push(StreamSubscriber::new(tx));
        ExecStreamReceiver {
            replay,
            live: Some(rx),
            session: Some(Arc::clone(self)),
            last_stdout_end: from_stdout_offset,
            last_stderr_end: from_stderr_offset,
            terminal_seen: false,
        }
    }
}

/// Receiver for replayed + live [`ExecStreamEvent`]s from a managed exec session.
///
/// Replays buffered output from the requested starting offsets first, then switches
/// seamlessly to live chunks with zero gaps or duplicates, ending with a terminal
/// [`ExecStreamEvent::Exited`] or [`ExecStreamEvent::Failed`] event.
pub struct ExecStreamReceiver {
    replay: VecDeque<ExecStreamEvent>,
    live: Option<mpsc::Receiver<ExecStreamEvent>>,
    session: Option<Arc<ExecSession>>,
    last_stdout_end: u64,
    last_stderr_end: u64,
    terminal_seen: bool,
}

impl ExecStreamReceiver {
    fn record_progress(&mut self, ev: &ExecStreamEvent) {
        match ev {
            ExecStreamEvent::Chunk {
                stream,
                offset,
                data,
            } => {
                let end = offset.saturating_add(data.len() as u64);
                match stream {
                    ExecOutputStream::Stdout => {
                        self.last_stdout_end = self.last_stdout_end.max(end);
                    }
                    ExecOutputStream::Stderr => {
                        self.last_stderr_end = self.last_stderr_end.max(end);
                    }
                }
            }
            ExecStreamEvent::Truncated {
                stream,
                dropped_until,
            } => match stream {
                ExecOutputStream::Stdout => {
                    self.last_stdout_end = self.last_stdout_end.max(*dropped_until);
                }
                ExecOutputStream::Stderr => {
                    self.last_stderr_end = self.last_stderr_end.max(*dropped_until);
                }
            },
            ExecStreamEvent::Exited { .. } | ExecStreamEvent::Failed { .. } => {}
        }
    }

    fn finalize_with_terminal(&mut self, terminal: ExecStreamEvent) -> ExecStreamEvent {
        self.live = None;
        if let Some(session) = self.session.take() {
            let guard = session.inner.lock().unwrap_or_else(|e| e.into_inner());
            let stdout_total = guard.stdout.total_written();
            let stderr_total = guard.stderr.total_written();
            drop(guard);
            let mut pending = VecDeque::new();
            if self.last_stdout_end < stdout_total {
                self.last_stdout_end = stdout_total;
                pending.push_back(ExecStreamEvent::Truncated {
                    stream: ExecOutputStream::Stdout,
                    dropped_until: stdout_total,
                });
            }
            if self.last_stderr_end < stderr_total {
                self.last_stderr_end = stderr_total;
                pending.push_back(ExecStreamEvent::Truncated {
                    stream: ExecOutputStream::Stderr,
                    dropped_until: stderr_total,
                });
            }
            if let Some(first) = pending.pop_front() {
                for ev in pending {
                    self.replay.push_back(ev);
                }
                self.replay.push_back(terminal);
                return first;
            }
        }
        self.terminal_seen = true;
        terminal
    }

    fn on_event(&mut self, ev: ExecStreamEvent) -> ExecStreamEvent {
        if matches!(
            ev,
            ExecStreamEvent::Exited { .. } | ExecStreamEvent::Failed { .. }
        ) {
            return self.finalize_with_terminal(ev);
        }
        self.record_progress(&ev);
        ev
    }

    fn fallback_terminal(&mut self) -> Option<ExecStreamEvent> {
        self.live = None;
        if self.terminal_seen {
            return None;
        }
        let session = self.session.as_ref()?;
        let ev = {
            let guard = session.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.terminal_event()?
        };
        Some(self.finalize_with_terminal(ev))
    }

    /// Block until the next stream event arrives, returning `None` after the terminal event.
    pub fn recv(&mut self) -> Option<ExecStreamEvent> {
        if let Some(ev) = self.replay.pop_front() {
            return Some(self.on_event(ev));
        }
        let rx = self.live.as_ref()?;
        match rx.recv() {
            Ok(ev) => Some(self.on_event(ev)),
            Err(_) => self.fallback_terminal(),
        }
    }

    /// Block up to `timeout` for the next stream event.
    pub fn recv_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<ExecStreamEvent, mpsc::RecvTimeoutError> {
        if let Some(ev) = self.replay.pop_front() {
            return Ok(self.on_event(ev));
        }
        let Some(rx) = self.live.as_ref() else {
            return Err(mpsc::RecvTimeoutError::Disconnected);
        };
        match rx.recv_timeout(timeout) {
            Ok(ev) => Ok(self.on_event(ev)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(mpsc::RecvTimeoutError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => self
                .fallback_terminal()
                .ok_or(mpsc::RecvTimeoutError::Disconnected),
        }
    }

    /// Return the next immediately available stream event without blocking.
    pub fn try_recv(&mut self) -> Result<ExecStreamEvent, mpsc::TryRecvError> {
        if let Some(ev) = self.replay.pop_front() {
            return Ok(self.on_event(ev));
        }
        let Some(rx) = self.live.as_ref() else {
            return Err(mpsc::TryRecvError::Disconnected);
        };
        match rx.try_recv() {
            Ok(ev) => Ok(self.on_event(ev)),
            Err(mpsc::TryRecvError::Empty) => Err(mpsc::TryRecvError::Empty),
            Err(mpsc::TryRecvError::Disconnected) => self
                .fallback_terminal()
                .ok_or(mpsc::TryRecvError::Disconnected),
        }
    }
}

impl Iterator for ExecStreamReceiver {
    type Item = ExecStreamEvent;

    fn next(&mut self) -> Option<Self::Item> {
        self.recv()
    }
}

#[derive(Default)]
struct ManagerRegistry {
    sessions: HashMap<ExecId, Arc<ExecSession>>,
    active_count: usize,
    completed_order: VecDeque<ExecId>,
    pump_threads: HashMap<ExecId, JoinHandle<()>>,
}

impl ManagerRegistry {
    fn take_finished_threads(&mut self) -> Vec<JoinHandle<()>> {
        let finished_ids: Vec<ExecId> = self
            .pump_threads
            .iter()
            .filter_map(|(&id, handle)| handle.is_finished().then_some(id))
            .collect();
        finished_ids
            .into_iter()
            .filter_map(|id| self.pump_threads.remove(&id))
            .collect()
    }

    fn evict_completed(&mut self) {
        while self.completed_order.len() > MAX_RETAINED_COMPLETED {
            if let Some(oldest) = self.completed_order.pop_front() {
                self.sessions.remove(&oldest);
            }
        }
    }
}

struct ExecManagerInner {
    executor: GuestExecutor,
    next_id: AtomicU64,
    shutdown: AtomicBool,
    registry: Mutex<ManagerRegistry>,
}

impl ExecManagerInner {
    fn mark_completed(&self, id: ExecId) {
        let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.active_count = reg.active_count.saturating_sub(1);
        reg.completed_order.push_back(id);
        reg.evict_completed();
    }

    fn session(&self, id: ExecId) -> Result<Arc<ExecSession>, ExecError> {
        let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.sessions
            .get(&id)
            .cloned()
            .ok_or(ExecError::NotFound(id))
    }
}

/// Thread-safe, cloneable manager for fire-and-forget and streaming guest exec sessions.
#[derive(Clone)]
pub struct ExecManager {
    inner: Arc<ExecManagerInner>,
}

impl ExecManager {
    pub(crate) fn new(executor: GuestExecutor) -> Self {
        Self {
            inner: Arc::new(ExecManagerInner {
                executor,
                next_id: AtomicU64::new(1),
                shutdown: AtomicBool::new(false),
                registry: Mutex::new(ManagerRegistry::default()),
            }),
        }
    }

    /// Spawn a new managed guest exec process and return an [`ExecHandle`] immediately.
    ///
    /// Launch failures (e.g. `ENOENT`, `EACCES`, `ESRCH`) are returned synchronously
    /// before an [`ExecHandle`] is created. Dropping the returned handle does NOT kill
    /// the background process.
    pub fn start(&self, req: RuntimeExec, opts: ExecStartOptions) -> Result<ExecHandle, ExecError> {
        req.validate()
            .map_err(|e| ExecError::InvalidArgument(e.to_string()))?;
        if self.inner.executor.is_exited() || self.inner.shutdown.load(Ordering::Acquire) {
            return Err(ExecError::SandboxExited);
        }

        let id = ExecId::new(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let session = Arc::new(ExecSession::new(id, opts.clamped_buffer_bytes()));
        let finished_threads = {
            let mut reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let finished = reg.take_finished_threads();
            if self.inner.shutdown.load(Ordering::Acquire) {
                return Err(ExecError::SandboxExited);
            }
            if reg.active_count >= MAX_ACTIVE_EXECS {
                return Err(ExecError::TooManyActive);
            }
            reg.active_count += 1;
            reg.sessions.insert(id, Arc::clone(&session));
            finished
        };
        for handle in finished_threads {
            let _ = handle.join();
        }

        let timeout = opts.effective_timeout(&req);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), Errno>>(1);

        let bg_inner = Arc::clone(&self.inner);
        let bg_session = Arc::clone(&session);
        let join_handle =
            match thread::Builder::new()
                .name("warden-exec-bg".into())
                .spawn(move || {
                    run_background_exec(bg_inner, bg_session, id, req, timeout, init_tx);
                }) {
                Ok(h) => h,
                Err(_) => {
                    let mut reg = self
                        .inner
                        .registry
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    reg.sessions.remove(&id);
                    reg.active_count = reg.active_count.saturating_sub(1);
                    return Err(ExecError::Errno(Errno::EAGAIN));
                }
            };

        match init_rx.recv() {
            Ok(Ok(())) => {
                let join_now = {
                    let mut reg = self
                        .inner
                        .registry
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    reg.evict_completed();
                    if self.inner.shutdown.load(Ordering::Acquire) {
                        Some(join_handle)
                    } else {
                        reg.pump_threads.insert(id, join_handle);
                        None
                    }
                };
                if let Some(handle) = join_now {
                    let _ = handle.join();
                }
                Ok(ExecHandle {
                    manager: self.clone(),
                    id,
                })
            }
            Ok(Err(errno)) => {
                {
                    let mut reg = self
                        .inner
                        .registry
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    reg.sessions.remove(&id);
                    reg.active_count = reg.active_count.saturating_sub(1);
                }
                let _ = join_handle.join();
                Err(ExecError::from_errno(errno))
            }
            Err(_) => {
                {
                    let mut reg = self
                        .inner
                        .registry
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    reg.sessions.remove(&id);
                    reg.active_count = reg.active_count.saturating_sub(1);
                }
                let _ = join_handle.join();
                Err(ExecError::Errno(Errno::EIO))
            }
        }
    }

    /// Return the current status snapshot of `id`.
    pub fn poll(&self, id: ExecId) -> Result<ExecStatus, ExecError> {
        Ok(self.inner.session(id)?.status())
    }

    /// Wait for `id` to reach a terminal state, optionally bounded by `timeout`.
    ///
    /// Returns `Ok(status)` once the process has exited/failed and all pipe bytes
    /// have been drained, or `Err(ExecError::TimedOut)` if `timeout` elapses first.
    pub fn wait(&self, id: ExecId, timeout: Option<Duration>) -> Result<ExecStatus, ExecError> {
        self.inner.session(id)?.wait(timeout)
    }

    /// Read an incremental slice of retained stdout/stderr bytes starting at the given offsets.
    pub fn output(
        &self,
        id: ExecId,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: usize,
    ) -> Result<ExecOutputSlice, ExecError> {
        Ok(self
            .inner
            .session(id)?
            .output(stdout_offset, stderr_offset, max_bytes))
    }

    /// Send POSIX signal `signo` (`1..=64`) to the exec session's thread group.
    ///
    /// Idempotent (`Ok(())`) if the session has already exited.
    pub fn kill(&self, id: ExecId, signo: i32) -> Result<(), ExecError> {
        if !(1..=64).contains(&signo) {
            return Err(ExecError::InvalidArgument(format!(
                "signal number {signo} out of range 1..=64"
            )));
        }
        let session = self.inner.session(id)?;
        let Some(group) = session.group_if_running() else {
            return Ok(());
        };
        self.inner.executor.signal_group(group, signo)
    }

    /// Subscribe to a live event stream for `id`, replaying retained output from
    /// `from_stdout_offset` and `from_stderr_offset` before switching seamlessly
    /// to live chunks with zero gaps or duplicates.
    pub fn subscribe_stream(
        &self,
        id: ExecId,
        from_stdout_offset: u64,
        from_stderr_offset: u64,
    ) -> Result<ExecStreamReceiver, ExecError> {
        let session = self.inner.session(id)?;
        Ok(session.subscribe(from_stdout_offset, from_stderr_offset))
    }

    /// Return status snapshots for all active and retained completed exec sessions.
    pub fn list(&self) -> Vec<ExecStatus> {
        let sessions: Vec<Arc<ExecSession>> = {
            let reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            reg.sessions.values().cloned().collect()
        };
        let mut statuses: Vec<ExecStatus> = sessions.iter().map(|s| s.status()).collect();
        statuses.sort_by_key(|s| s.id);
        statuses
    }

    /// Latch teardown and kill every task in the sandbox (used during sandbox termination).
    pub(crate) fn kill_all(&self) {
        self.inner.shutdown.store(true, Ordering::Release);
        self.inner.executor.kill_all();
    }

    /// Signal all active background execs and join every background pump thread cleanly.
    pub(crate) fn shutdown(&self) {
        self.kill_all();
        let handles: Vec<JoinHandle<()>> = {
            let mut reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            reg.pump_threads.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

/// Ergonomic handle to a single managed exec session.
///
/// Dropping an [`ExecHandle`] does **not** kill or cancel the background process;
/// callers can reconnect later via [`ExecManager`] using [`ExecHandle::id`].
#[derive(Clone)]
pub struct ExecHandle {
    manager: ExecManager,
    id: ExecId,
}

impl std::fmt::Debug for ExecHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecHandle").field("id", &self.id).finish()
    }
}

impl ExecHandle {
    /// Return the opaque [`ExecId`] for this exec session.
    pub fn id(&self) -> ExecId {
        self.id
    }

    /// Poll current status of this exec session.
    pub fn poll(&self) -> Result<ExecStatus, ExecError> {
        self.manager.poll(self.id)
    }

    /// Wait for this exec session to finish, optionally bounded by `timeout`.
    pub fn wait(&self, timeout: Option<Duration>) -> Result<ExecStatus, ExecError> {
        self.manager.wait(self.id, timeout)
    }

    /// Read incremental stdout/stderr output slices from the given offsets.
    pub fn output(
        &self,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: usize,
    ) -> Result<ExecOutputSlice, ExecError> {
        self.manager
            .output(self.id, stdout_offset, stderr_offset, max_bytes)
    }

    /// Send POSIX signal `signo` (`1..=64`) to this exec session.
    pub fn kill(&self, signo: i32) -> Result<(), ExecError> {
        self.manager.kill(self.id, signo)
    }

    /// Subscribe to a replayed + live [`ExecStreamReceiver`] starting at the given offsets.
    pub fn stream(
        &self,
        from_stdout_offset: u64,
        from_stderr_offset: u64,
    ) -> Result<ExecStreamReceiver, ExecError> {
        self.manager
            .subscribe_stream(self.id, from_stdout_offset, from_stderr_offset)
    }
}

struct CompletionGuard {
    inner: Arc<ExecManagerInner>,
    session: Arc<ExecSession>,
    id: ExecId,
    completed: bool,
}

impl CompletionGuard {
    fn complete(mut self, state: ExecState) {
        self.completed = true;
        self.session.finish(state);
        self.inner.mark_completed(self.id);
    }
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.session.finish(ExecState::Failed {
                code: -Errno::EIO.raw(),
                message: "sandbox exec: background pump terminated unexpectedly".into(),
            });
            self.inner.mark_completed(self.id);
        }
    }
}

fn run_background_exec(
    inner: Arc<ExecManagerInner>,
    session: Arc<ExecSession>,
    id: ExecId,
    req: RuntimeExec,
    timeout: Option<Duration>,
    init_tx: mpsc::SyncSender<Result<(), Errno>>,
) {
    let executor = &inner.executor;
    // Acquire the teardown gate before registering a thread so sleeping on a host lock
    // can never strand an online thread across a quiescent barrier.
    let active = match executor.try_acquire_teardown() {
        Ok(guard) => guard,
        Err(errno) => {
            let _ = init_tx.send(Err(errno));
            return;
        }
    };
    let _active_exec = executor.track_active_exec();
    let Some(k) = executor.upgrade_kernel() else {
        let _ = init_tx.send(Err(Errno::ESRCH));
        return;
    };
    let mut thread = executor.register_thread();
    let spawned = match executor.spawn_process(&k, &thread, req) {
        Ok(s) => s,
        Err(errno) => {
            let _ = init_tx.send(Err(errno));
            return;
        }
    };

    session.set_running(spawned.pid, spawned.group);
    let completion = CompletionGuard {
        inner: Arc::clone(&inner),
        session: Arc::clone(&session),
        id,
        completed: false,
    };
    let _ = init_tx.send(Ok(()));

    let Some(vfs) = k.vfs() else {
        k.finish_supervised(spawned.group, true, &thread);
        completion.complete(ExecState::Failed {
            code: -Errno::ENOSYS.raw(),
            message: format!(
                "sandbox exec: {}",
                std::io::Error::from_raw_os_error(Errno::ENOSYS.raw())
            ),
        });
        drop(thread);
        drop(k);
        drop(_active_exec);
        drop(active);
        return;
    };

    let deadline = timeout.map(|d| Instant::now() + d);
    let mut exit: Option<TaskExit> = None;
    let mut tmp = [0u8; READ_BATCH];

    let outcome: Result<TaskExit, Errno> = loop {
        if executor.is_exited() || inner.shutdown.load(Ordering::Acquire) {
            break Err(Errno::ESRCH);
        }
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            break Err(Errno::ETIMEDOUT);
        }

        let out = drain_to_session(
            vfs,
            &thread,
            &spawned.readers,
            0,
            ExecOutputStream::Stdout,
            &session,
            &mut tmp,
        );
        let out = match out {
            Ok(r) => r,
            Err(e) => break Err(e),
        };
        let err = drain_to_session(
            vfs,
            &thread,
            &spawned.readers,
            1,
            ExecOutputStream::Stderr,
            &session,
            &mut tmp,
        );
        let err = match err {
            Ok(r) => r,
            Err(e) => break Err(e),
        };

        if matches!(out, PumpRead::Data) || matches!(err, PumpRead::Data) {
            thread.quiesce();
            continue;
        }
        if let Some(exit_val) = exit {
            if matches!((out, err), (PumpRead::Eof, PumpRead::Eof)) {
                break Ok(exit_val);
            }
            // A descendant can inherit a pipe after the command leader exits.
            thread.while_offline(|| thread::sleep(Duration::from_millis(1)));
        } else {
            match thread.while_offline(|| spawned.done.recv_timeout(Duration::from_millis(1))) {
                Ok(v) => exit = Some(v),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break Err(Errno::EIO),
            }
        }
    };

    vfs.close_all_fds(&thread, &spawned.readers);
    k.finish_supervised(spawned.group, outcome.is_err(), &thread);
    if outcome.is_err() && !executor.is_exited() {
        let reap_deadline = Instant::now() + KILL_REAP_WAIT;
        thread.while_offline(|| {
            while !executor.is_exited() {
                let rem = reap_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                match spawned.done.recv_timeout(rem.min(Duration::from_millis(5))) {
                    Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            while executor.active_exec_count() == 1
                && k.has_supervised_commands()
                && !executor.is_exited()
                && Instant::now() < reap_deadline
            {
                thread::sleep(Duration::from_millis(1));
            }
        });
    }

    let terminal_state = match outcome {
        Ok(TaskExit::Exited(c) | TaskExit::GroupExited(c)) => ExecState::Exited {
            exit_code: c,
            signal: None,
        },
        Ok(TaskExit::Signaled { signo, .. }) => ExecState::Exited {
            exit_code: 128 + signo,
            signal: Some(signo),
        },
        Err(errno) => ExecState::Failed {
            code: -errno.raw(),
            message: format!(
                "sandbox exec: {}",
                std::io::Error::from_raw_os_error(errno.raw())
            ),
        },
    };
    completion.complete(terminal_state);
    drop(thread);
    drop(k);
    drop(_active_exec);
    drop(active);
}

enum PumpRead {
    Data,
    Empty,
    Eof,
}

fn drain_to_session(
    vfs: &rvisor_kernel_fs::Vfs,
    thread: &rvisor_kernel_table::RegisteredThread,
    readers: &rvisor_kernel_fs::FdTable,
    fd: u32,
    stream: ExecOutputStream,
    session: &ExecSession,
    tmp: &mut [u8],
) -> Result<PumpRead, Errno> {
    match vfs.read(thread, readers, fd, tmp) {
        Ok(n) if n > 0 => {
            session.push_chunk(stream, &tmp[..n]);
            Ok(PumpRead::Data)
        }
        Ok(_) => Ok(PumpRead::Eof),
        Err(Errno::EAGAIN) => Ok(PumpRead::Empty),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[path = "manager_test.rs"]
mod tests;
