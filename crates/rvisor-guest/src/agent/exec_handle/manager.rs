//! Managed guest exec sessions with bounded output rings, live streaming, and process-group cleanup.

use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, Signal, kill_process, kill_process_group, pidfd_open};
use rvisor_protocol::{
    MAX_EXEC_OUTPUT_BYTES, MAX_EXEC_STREAM_CHUNK_BYTES, RuntimeExecOutputSlice, RuntimeExecStart,
    RuntimeExecState, RuntimeExecStatus, RuntimeExecStreamEvent, RuntimeExecStreamKind,
};

use super::output_ring::{OutputRing, clamp_buffer_bytes};
use crate::agent::{AgentConfig, DEFAULT_PATH};

/// Maximum number of completed managed exec sessions retained for post-exit queries.
pub(crate) const MAX_RETAINED_COMPLETED: usize = 128;

const READ_BATCH: usize = 16 * 1024;
const REPLAY_CHUNK_BYTES: usize = READ_BATCH;
const SUBSCRIBER_CHANNEL_CAPACITY: usize = 512;
const POST_EXIT_DRAIN: Duration = Duration::from_millis(50);
const MAX_ERROR_MESSAGE_BYTES: usize = 512;

pub(crate) const ERRNO_ENOENT: i32 = -Errno::NOENT.raw_os_error();
pub(crate) const ERRNO_EIO: i32 = -Errno::IO.raw_os_error();
pub(crate) const ERRNO_EAGAIN: i32 = -Errno::AGAIN.raw_os_error();
pub(crate) const ERRNO_EBUSY: i32 = -Errno::BUSY.raw_os_error();
pub(crate) const ERRNO_EINVAL: i32 = -Errno::INVAL.raw_os_error();
pub(crate) const ERRNO_ETIMEDOUT: i32 = -Errno::TIMEDOUT.raw_os_error();

/// Result of [`ManagedExecManager::start`].
pub(crate) struct StartedExec {
    pub(crate) exec_id: u64,
    pub(crate) pid: u32,
    pub(crate) stream: Option<ExecStreamReceiver>,
}

struct StreamSubscriber {
    exec_id: u64,
    tx: mpsc::SyncSender<RuntimeExecStreamEvent>,
    stdout_lagged_until: Option<u64>,
    stderr_lagged_until: Option<u64>,
}

impl StreamSubscriber {
    fn new(exec_id: u64, tx: mpsc::SyncSender<RuntimeExecStreamEvent>) -> Self {
        Self {
            exec_id,
            tx,
            stdout_lagged_until: None,
            stderr_lagged_until: None,
        }
    }

    fn lag_slot(&mut self, stream: RuntimeExecStreamKind) -> &mut Option<u64> {
        match stream {
            RuntimeExecStreamKind::Stdout => &mut self.stdout_lagged_until,
            RuntimeExecStreamKind::Stderr => &mut self.stderr_lagged_until,
        }
    }

    fn deliver_chunk(&mut self, stream: RuntimeExecStreamKind, offset: u64, data: &[u8]) -> bool {
        let end_offset = offset.saturating_add(data.len() as u64);
        if let Some(dropped_until) = *self.lag_slot(stream) {
            match self.tx.try_send(RuntimeExecStreamEvent::Truncated {
                exec_id: self.exec_id,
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
        match self.tx.try_send(RuntimeExecStreamEvent::Chunk {
            exec_id: self.exec_id,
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

    fn deliver_terminal(mut self, state: RuntimeExecState) {
        if let Some(dropped_until) = self.stdout_lagged_until.take() {
            let _ = self.tx.try_send(RuntimeExecStreamEvent::Truncated {
                exec_id: self.exec_id,
                stream: RuntimeExecStreamKind::Stdout,
                dropped_until,
            });
        }
        if let Some(dropped_until) = self.stderr_lagged_until.take() {
            let _ = self.tx.try_send(RuntimeExecStreamEvent::Truncated {
                exec_id: self.exec_id,
                stream: RuntimeExecStreamKind::Stderr,
                dropped_until,
            });
        }
        let _ = self.tx.try_send(RuntimeExecStreamEvent::Done {
            exec_id: self.exec_id,
            state,
        });
    }
}

struct SessionState {
    exec_id: u64,
    state: RuntimeExecState,
    pgid: Option<Pid>,
    stdout: OutputRing,
    stderr: OutputRing,
    done: bool,
    subscribers: Vec<StreamSubscriber>,
}

impl SessionState {
    fn new(exec_id: u64, pid: u32, pgid: Pid, ring_capacity: usize) -> Self {
        Self {
            exec_id,
            state: RuntimeExecState::Running { pid },
            pgid: Some(pgid),
            stdout: OutputRing::new(ring_capacity),
            stderr: OutputRing::new(ring_capacity),
            done: false,
            subscribers: Vec::new(),
        }
    }

    fn status(&self) -> RuntimeExecStatus {
        RuntimeExecStatus {
            exec_id: self.exec_id,
            state: self.state.clone(),
            stdout_bytes: self.stdout.total_written(),
            stderr_bytes: self.stderr.total_written(),
            stdout_dropped_bytes: self.stdout.base_offset(),
            stderr_dropped_bytes: self.stderr.base_offset(),
        }
    }

    fn push_chunk(&mut self, stream: RuntimeExecStreamKind, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        for piece in data.chunks(MAX_EXEC_STREAM_CHUNK_BYTES) {
            let offset = match stream {
                RuntimeExecStreamKind::Stdout => self.stdout.push(piece),
                RuntimeExecStreamKind::Stderr => self.stderr.push(piece),
            };
            self.subscribers
                .retain_mut(|sub| sub.deliver_chunk(stream, offset, piece));
        }
    }

    fn finish(&mut self, state: RuntimeExecState) {
        if self.done {
            return;
        }
        self.state = state.clone();
        self.pgid = None;
        self.done = true;
        for sub in self.subscribers.drain(..) {
            sub.deliver_terminal(state.clone());
        }
    }
}

struct ExecSession {
    exec_id: u64,
    cancelled: AtomicBool,
    inner: Mutex<SessionState>,
}

impl ExecSession {
    fn new(exec_id: u64, pid: u32, pgid: Pid, ring_capacity: usize) -> Self {
        Self {
            exec_id,
            cancelled: AtomicBool::new(false),
            inner: Mutex::new(SessionState::new(exec_id, pid, pgid, ring_capacity)),
        }
    }

    fn push_chunk(&self, stream: RuntimeExecStreamKind, data: &[u8]) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_chunk(stream, data);
    }

    fn finish(&self, state: RuntimeExecState) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.finish(state);
    }

    fn status(&self) -> RuntimeExecStatus {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.status()
    }

    fn output(
        &self,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: usize,
    ) -> RuntimeExecOutputSlice {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (stdout_off, stdout, stdout_next) = guard.stdout.read_from(stdout_offset, max_bytes);
        let (stderr_off, stderr, stderr_next) = guard.stderr.read_from(stderr_offset, max_bytes);
        RuntimeExecOutputSlice {
            exec_id: self.exec_id,
            stdout,
            stdout_offset: stdout_off,
            stdout_next_offset: stdout_next,
            stderr,
            stderr_offset: stderr_off,
            stderr_next_offset: stderr_next,
            done: guard.done,
        }
    }

    fn send_signal(&self, sig: Signal) -> Result<(), (i32, String)> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.done {
            return Ok(());
        }
        let Some(pgid) = guard.pgid else {
            return Ok(());
        };
        match kill_process_group(pgid, sig) {
            Ok(()) => Ok(()),
            Err(Errno::SRCH) => match kill_process(pgid, sig) {
                Ok(()) | Err(Errno::SRCH) => Ok(()),
                Err(err) => Err((-err.raw_os_error(), format!("sandbox exec kill: {err}"))),
            },
            Err(err) => Err((-err.raw_os_error(), format!("sandbox exec kill: {err}"))),
        }
    }

    fn cancel_and_kill(&self) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.cancelled.store(true, Ordering::Release);
        if let Some(pgid) = guard.pgid {
            let _ = kill_process_group(pgid, Signal::KILL);
            let _ = kill_process(pgid, Signal::KILL);
        }
    }

    fn subscribe(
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

    fn subscribe_with_capacity(
        self: &Arc<Self>,
        from_stdout_offset: u64,
        from_stderr_offset: u64,
        channel_capacity: usize,
    ) -> ExecStreamReceiver {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut replay = VecDeque::new();
        for (stream, ring, from_off) in [
            (
                RuntimeExecStreamKind::Stdout,
                &guard.stdout,
                from_stdout_offset,
            ),
            (
                RuntimeExecStreamKind::Stderr,
                &guard.stderr,
                from_stderr_offset,
            ),
        ] {
            if from_off < ring.base_offset() {
                replay.push_back(RuntimeExecStreamEvent::Truncated {
                    exec_id: self.exec_id,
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
                replay.push_back(RuntimeExecStreamEvent::Chunk {
                    exec_id: self.exec_id,
                    stream,
                    offset: actual_start,
                    data,
                });
                cursor = next;
            }
        }
        if guard.done {
            replay.push_back(RuntimeExecStreamEvent::Done {
                exec_id: self.exec_id,
                state: guard.state.clone(),
            });
            return ExecStreamReceiver {
                exec_id: self.exec_id,
                replay,
                live: None,
                session: None,
                last_stdout_end: from_stdout_offset.max(guard.stdout.total_written()),
                last_stderr_end: from_stderr_offset.max(guard.stderr.total_written()),
                terminal_seen: false,
            };
        }
        let (tx, rx) = mpsc::sync_channel(channel_capacity.max(1));
        guard
            .subscribers
            .push(StreamSubscriber::new(self.exec_id, tx));
        ExecStreamReceiver {
            exec_id: self.exec_id,
            replay,
            live: Some(rx),
            session: Some(Arc::clone(self)),
            last_stdout_end: from_stdout_offset,
            last_stderr_end: from_stderr_offset,
            terminal_seen: false,
        }
    }
}

/// Receiver for replayed and live [`RuntimeExecStreamEvent`]s from a managed exec session.
pub(crate) struct ExecStreamReceiver {
    exec_id: u64,
    replay: VecDeque<RuntimeExecStreamEvent>,
    live: Option<mpsc::Receiver<RuntimeExecStreamEvent>>,
    session: Option<Arc<ExecSession>>,
    last_stdout_end: u64,
    last_stderr_end: u64,
    terminal_seen: bool,
}

impl ExecStreamReceiver {
    fn record_progress(&mut self, ev: &RuntimeExecStreamEvent) {
        match ev {
            RuntimeExecStreamEvent::Chunk {
                stream,
                offset,
                data,
                ..
            } => {
                let end = offset.saturating_add(data.len() as u64);
                match stream {
                    RuntimeExecStreamKind::Stdout => {
                        self.last_stdout_end = self.last_stdout_end.max(end);
                    }
                    RuntimeExecStreamKind::Stderr => {
                        self.last_stderr_end = self.last_stderr_end.max(end);
                    }
                }
            }
            RuntimeExecStreamEvent::Truncated {
                stream,
                dropped_until,
                ..
            } => match stream {
                RuntimeExecStreamKind::Stdout => {
                    self.last_stdout_end = self.last_stdout_end.max(*dropped_until);
                }
                RuntimeExecStreamKind::Stderr => {
                    self.last_stderr_end = self.last_stderr_end.max(*dropped_until);
                }
            },
            RuntimeExecStreamEvent::Done { .. } => {}
        }
    }

    fn finalize_with_terminal(
        &mut self,
        terminal: RuntimeExecStreamEvent,
    ) -> RuntimeExecStreamEvent {
        self.live = None;
        if let Some(session) = self.session.take() {
            let guard = session.inner.lock().unwrap_or_else(|e| e.into_inner());
            let stdout_total = guard.stdout.total_written();
            let stderr_total = guard.stderr.total_written();
            drop(guard);
            let mut pending = VecDeque::new();
            if self.last_stdout_end < stdout_total {
                self.last_stdout_end = stdout_total;
                pending.push_back(RuntimeExecStreamEvent::Truncated {
                    exec_id: self.exec_id,
                    stream: RuntimeExecStreamKind::Stdout,
                    dropped_until: stdout_total,
                });
            }
            if self.last_stderr_end < stderr_total {
                self.last_stderr_end = stderr_total;
                pending.push_back(RuntimeExecStreamEvent::Truncated {
                    exec_id: self.exec_id,
                    stream: RuntimeExecStreamKind::Stderr,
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

    fn on_event(&mut self, ev: RuntimeExecStreamEvent) -> RuntimeExecStreamEvent {
        if matches!(ev, RuntimeExecStreamEvent::Done { .. }) {
            return self.finalize_with_terminal(ev);
        }
        self.record_progress(&ev);
        ev
    }

    fn fallback_terminal(&mut self) -> Option<RuntimeExecStreamEvent> {
        self.live = None;
        if self.terminal_seen {
            return None;
        }
        let session = self.session.as_ref()?;
        let state = {
            let guard = session.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.done {
                return None;
            }
            guard.state.clone()
        };
        Some(self.finalize_with_terminal(RuntimeExecStreamEvent::Done {
            exec_id: self.exec_id,
            state,
        }))
    }

    /// Block until the next stream event arrives, returning `None` after `Done`.
    pub(crate) fn recv(&mut self) -> Option<RuntimeExecStreamEvent> {
        if let Some(ev) = self.replay.pop_front() {
            return Some(self.on_event(ev));
        }
        let rx = self.live.as_ref()?;
        match rx.recv() {
            Ok(ev) => Some(self.on_event(ev)),
            Err(_) => self.fallback_terminal(),
        }
    }
}

#[derive(Default)]
struct ManagerRegistry {
    sessions: HashMap<u64, Arc<ExecSession>>,
    completed_order: VecDeque<u64>,
    pump_threads: HashMap<u64, JoinHandle<()>>,
}

impl ManagerRegistry {
    fn take_finished_threads(&mut self) -> Vec<JoinHandle<()>> {
        let finished_ids: Vec<u64> = self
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

struct ManagerInner {
    next_id: AtomicU64,
    shutdown: AtomicBool,
    max_concurrent_execs: usize,
    in_flight: Arc<AtomicUsize>,
    registry: Mutex<ManagerRegistry>,
}

impl ManagerInner {
    fn mark_completed(&self, exec_id: u64) {
        let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.completed_order.push_back(exec_id);
        reg.evict_completed();
    }

    fn session(&self, exec_id: u64) -> Result<Arc<ExecSession>, (i32, String)> {
        let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.sessions
            .get(&exec_id)
            .cloned()
            .ok_or_else(|| (ERRNO_ENOENT, format!("exec session {exec_id} not found")))
    }
}

/// Manages guest child processes spawned via `RuntimeControlMessage::ExecStart`.
pub(crate) struct ManagedExecManager {
    inner: Arc<ManagerInner>,
}

impl ManagedExecManager {
    pub(crate) fn new(max_concurrent_execs: usize, in_flight: Arc<AtomicUsize>) -> Self {
        Self {
            inner: Arc::new(ManagerInner {
                next_id: AtomicU64::new(1),
                shutdown: AtomicBool::new(false),
                max_concurrent_execs,
                in_flight,
                registry: Mutex::new(ManagerRegistry::default()),
            }),
        }
    }

    /// Start a managed guest exec session and return its assigned ID, PID, and optional live stream.
    pub(crate) fn start(
        &self,
        req: RuntimeExecStart,
        config: &AgentConfig,
    ) -> Result<StartedExec, (i32, String)> {
        if let Err(err) = req.validate() {
            return Err((ERRNO_EINVAL, format!("sandbox exec: {err}")));
        }
        if self.inner.shutdown.load(Ordering::Acquire) {
            return Err((ERRNO_EIO, "agent session shutting down".into()));
        }

        let acquired = self
            .inner
            .in_flight
            .try_update(Ordering::Acquire, Ordering::Relaxed, |n| {
                (n < self.inner.max_concurrent_execs).then_some(n + 1)
            })
            .is_ok();
        if !acquired {
            return Err((ERRNO_EBUSY, "too many concurrent sandbox execs".into()));
        }
        let slot = ManagedSlotGuard(Arc::clone(&self.inner.in_flight));

        let mut env = config.default_env.clone();
        env.extend(req.exec.env);
        env.entry("PATH".into())
            .or_insert_with(|| DEFAULT_PATH.into());

        let stdin_bytes = req.stdin;
        let mut cmd = Command::new(&req.exec.argv[0]);
        cmd.args(&req.exec.argv[1..])
            .env_clear()
            .envs(&env)
            .stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        if let Some(wd) = &req.exec.workdir {
            cmd.current_dir(wd);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => return Err((io_errno(&err), format!("sandbox exec: {err}"))),
        };
        if let (Some(bytes), Some(mut child_stdin)) = (stdin_bytes, child.stdin.take()) {
            let _ = thread::Builder::new()
                .name("vivid-exec-stdin".into())
                .spawn(move || {
                    let _ = child_stdin.write_all(&bytes);
                });
        }
        let pid = child.id();
        let pgid = Pid::from_child(&child);
        let exec_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let ring_capacity = clamp_buffer_bytes(req.max_output_buffer_bytes);
        let session = Arc::new(ExecSession::new(exec_id, pid, pgid, ring_capacity));
        let child_guard = ManagedChildGuard::new(child, pgid, Arc::clone(&session));

        let pidfd = match pidfd_open(pgid, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(err) => {
                let io_err = io::Error::from(err);
                return Err((io_errno(&io_err), format!("sandbox exec: {io_err}")));
            }
        };

        let finished_threads = {
            let mut reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let finished = reg.take_finished_threads();
            if self.inner.shutdown.load(Ordering::Acquire) {
                return Err((ERRNO_EIO, "agent session shutting down".into()));
            }
            reg.sessions.insert(exec_id, Arc::clone(&session));
            finished
        };
        for handle in finished_threads {
            let _ = handle.join();
        }

        let stream = req.stream.then(|| session.subscribe(0, 0));
        let timeout = (!req.detached).then(|| Duration::from_millis(req.exec.timeout_ms));

        let bg_inner = Arc::clone(&self.inner);
        let bg_session = Arc::clone(&session);
        let join_handle = match thread::Builder::new()
            .name(format!("vivid-exec-bg-{exec_id}"))
            .spawn(move || {
                run_managed_exec(bg_inner, bg_session, child_guard, pidfd, timeout, slot);
            }) {
            Ok(h) => h,
            Err(_) => {
                let mut reg = self
                    .inner
                    .registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                reg.sessions.remove(&exec_id);
                return Err((ERRNO_EAGAIN, "could not start sandbox exec".into()));
            }
        };

        let join_now = {
            let mut reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.inner.shutdown.load(Ordering::Acquire) {
                Some(join_handle)
            } else {
                reg.pump_threads.insert(exec_id, join_handle);
                None
            }
        };
        if let Some(handle) = join_now {
            session.cancel_and_kill();
            let _ = handle.join();
            return Err((ERRNO_EIO, "agent session shutting down".into()));
        }

        Ok(StartedExec {
            exec_id,
            pid,
            stream,
        })
    }

    /// Return the current status snapshot of `exec_id`.
    pub(crate) fn poll(&self, exec_id: u64) -> Result<RuntimeExecStatus, (i32, String)> {
        Ok(self.inner.session(exec_id)?.status())
    }

    /// Read a bounded slice of buffered stdout/stderr starting at the given offsets.
    pub(crate) fn output(
        &self,
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: u32,
    ) -> Result<RuntimeExecOutputSlice, (i32, String)> {
        let limit = if max_bytes == 0 {
            MAX_EXEC_OUTPUT_BYTES
        } else {
            (max_bytes as usize).min(MAX_EXEC_OUTPUT_BYTES)
        };
        Ok(self
            .inner
            .session(exec_id)?
            .output(stdout_offset, stderr_offset, limit))
    }

    /// Send POSIX signal `signo` (`1..=64`) to a running managed exec session.
    ///
    /// Idempotent (`Ok(())`) if the session has already reached a terminal state.
    pub(crate) fn kill(&self, exec_id: u64, signo: i32) -> Result<(), (i32, String)> {
        if !(1..=64).contains(&signo) {
            return Err((
                ERRNO_EINVAL,
                format!("signal number {signo} out of range 1..=64"),
            ));
        }
        let Some(sig) = Signal::from_named_raw(signo) else {
            return Err((ERRNO_EINVAL, format!("unsupported signal number {signo}")));
        };
        let session = self.inner.session(exec_id)?;
        session.send_signal(sig)
    }

    /// Subscribe to gap-free replayed and live events for `exec_id`.
    pub(crate) fn subscribe(
        &self,
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
    ) -> Result<ExecStreamReceiver, (i32, String)> {
        let session = self.inner.session(exec_id)?;
        Ok(session.subscribe(stdout_offset, stderr_offset))
    }

    /// Non-blocking cancellation of every running managed exec (safe to call from write-error paths).
    pub(crate) fn cancel_all(&self) {
        self.inner.shutdown.store(true, Ordering::Release);
        let sessions: Vec<Arc<ExecSession>> = {
            let reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            reg.sessions.values().cloned().collect()
        };
        for session in sessions {
            session.cancel_and_kill();
        }
    }

    /// Kill every running managed exec and join all background pump threads cleanly.
    pub(crate) fn shutdown_all(&self) {
        self.cancel_all();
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

struct ManagedSlotGuard(Arc<AtomicUsize>);

impl Drop for ManagedSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

struct ManagedChildGuard {
    child: Option<Child>,
    pgid: Pid,
    session: Arc<ExecSession>,
}

impl ManagedChildGuard {
    fn new(child: Child, pgid: Pid, session: Arc<ExecSession>) -> Self {
        Self {
            child: Some(child),
            pgid,
            session,
        }
    }

    fn take_pipes(&mut self) -> (ChildStdout, ChildStderr) {
        let child = self.child.as_mut().expect("child still live");
        (
            child.stdout.take().expect("stdout piped"),
            child.stderr.take().expect("stderr piped"),
        )
    }

    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        let mut guard = self.session.inner.lock().unwrap_or_else(|e| e.into_inner());
        let status = child.try_wait()?;
        if status.is_some() {
            guard.pgid = None;
            self.child = None;
        }
        Ok(status)
    }
}

impl Drop for ManagedChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        {
            let mut guard = self.session.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.pgid = None;
            let _ = kill_process_group(self.pgid, Signal::KILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

struct CompletionGuard {
    inner: Arc<ManagerInner>,
    session: Arc<ExecSession>,
    exec_id: u64,
    slot: Option<ManagedSlotGuard>,
    completed: bool,
}

impl CompletionGuard {
    fn complete(mut self, state: RuntimeExecState) {
        self.completed = true;
        self.inner.mark_completed(self.exec_id);
        self.session.finish(state);
        drop(self.slot.take());
    }
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.inner.mark_completed(self.exec_id);
            self.session.finish(failed_state(
                ERRNO_EIO,
                "sandbox exec: background pump terminated unexpectedly",
            ));
            drop(self.slot.take());
        }
    }
}

enum ManagedExecFail {
    Cancelled,
    TimedOut,
    Io(io::Error),
}

enum ReadStep {
    More,
    Eof,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PollTimeout {
    Infinite,
    Duration(Duration),
    Expired,
}

#[derive(Default)]
struct PollReady {
    pidfd: bool,
    stdout: bool,
    stderr: bool,
}

fn run_managed_exec(
    inner: Arc<ManagerInner>,
    session: Arc<ExecSession>,
    mut child: ManagedChildGuard,
    pidfd: OwnedFd,
    timeout: Option<Duration>,
    slot: ManagedSlotGuard,
) {
    let completion = CompletionGuard {
        inner: Arc::clone(&inner),
        session: Arc::clone(&session),
        exec_id: session.exec_id,
        slot: Some(slot),
        completed: false,
    };

    let mut pidfd = Some(pidfd);
    let (stdout_raw, stderr_raw) = child.take_pipes();
    let mut stdout_pipe = Some(stdout_raw);
    let mut stderr_pipe = Some(stderr_raw);
    let mut exit_status: Option<ExitStatus> = None;
    let mut drain_deadline: Option<Instant> = None;
    let deadline = timeout.map(|d| Instant::now() + d);
    let mut tmp = [0u8; READ_BATCH];

    let outcome = loop {
        if session.cancelled.load(Ordering::Acquire) || inner.shutdown.load(Ordering::Acquire) {
            break Err(ManagedExecFail::Cancelled);
        }

        if stdout_pipe.is_none()
            && stderr_pipe.is_none()
            && let Some(st) = exit_status
        {
            break Ok(st);
        }

        let now = Instant::now();
        if let Some(st) = exit_status
            && let Some(dd) = drain_deadline
            && now >= dd
        {
            break Ok(st);
        }

        let wait = match poll_wait(now, deadline, drain_deadline) {
            PollTimeout::Expired => break Err(ManagedExecFail::TimedOut),
            PollTimeout::Infinite => None,
            PollTimeout::Duration(d) => Some(d),
        };

        let ready = match poll_fds(
            pidfd.as_ref(),
            stdout_pipe.as_ref(),
            stderr_pipe.as_ref(),
            wait,
        ) {
            Ok(Some(ready)) => ready,
            Ok(None) => continue,
            Err(e) => break Err(ManagedExecFail::Io(e)),
        };

        if session.cancelled.load(Ordering::Acquire) || inner.shutdown.load(Ordering::Acquire) {
            break Err(ManagedExecFail::Cancelled);
        }

        if let Some(st) = exit_status
            && !ready.stdout
            && !ready.stderr
        {
            break Ok(st);
        }

        if ready.stdout
            && let Some(pipe) = stdout_pipe.as_mut()
        {
            match read_pipe_once(pipe, RuntimeExecStreamKind::Stdout, &session, &mut tmp) {
                Ok(ReadStep::More) => {}
                Ok(ReadStep::Eof) => stdout_pipe = None,
                Err(e) => break Err(ManagedExecFail::Io(e)),
            }
        }
        if ready.stderr
            && let Some(pipe) = stderr_pipe.as_mut()
        {
            match read_pipe_once(pipe, RuntimeExecStreamKind::Stderr, &session, &mut tmp) {
                Ok(ReadStep::More) => {}
                Ok(ReadStep::Eof) => stderr_pipe = None,
                Err(e) => break Err(ManagedExecFail::Io(e)),
            }
        }

        if ready.pidfd && exit_status.is_none() {
            match child.try_reap() {
                Ok(Some(st)) => {
                    exit_status = Some(st);
                    pidfd = None;
                    drain_deadline = Some(Instant::now() + POST_EXIT_DRAIN);
                }
                Ok(None) => {}
                Err(e) => break Err(ManagedExecFail::Io(e)),
            }
        }
    };

    // Ensure child process group is killed and reaped before transitioning to terminal state.
    drop(child);

    let terminal_state = match outcome {
        Ok(st) => exit_status_to_state(st),
        Err(ManagedExecFail::Cancelled) => failed_state(ERRNO_EIO, "sandbox exec: session closed"),
        Err(ManagedExecFail::TimedOut) => failed_state(ERRNO_ETIMEDOUT, "sandbox exec: timed out"),
        Err(ManagedExecFail::Io(err)) => {
            failed_state(io_errno(&err), format!("sandbox exec: {err}"))
        }
    };
    completion.complete(terminal_state);
}

fn poll_wait(
    now: Instant,
    deadline: Option<Instant>,
    drain_deadline: Option<Instant>,
) -> PollTimeout {
    match (drain_deadline, deadline) {
        (Some(dd), _) => PollTimeout::Duration(dd.saturating_duration_since(now)),
        (None, Some(dl)) => {
            if now < dl {
                PollTimeout::Duration(dl - now)
            } else {
                PollTimeout::Expired
            }
        }
        (None, None) => PollTimeout::Infinite,
    }
}

fn poll_fds(
    pidfd: Option<&OwnedFd>,
    stdout: Option<&ChildStdout>,
    stderr: Option<&ChildStderr>,
    timeout: Option<Duration>,
) -> io::Result<Option<PollReady>> {
    let first: BorrowedFd<'_> = if let Some(fd) = pidfd {
        fd.as_fd()
    } else if let Some(fd) = stdout {
        fd.as_fd()
    } else if let Some(fd) = stderr {
        fd.as_fd()
    } else {
        return Ok(Some(PollReady::default()));
    };

    let mut fds = [
        PollFd::from_borrowed_fd(first, PollFlags::empty()),
        PollFd::from_borrowed_fd(first, PollFlags::empty()),
        PollFd::from_borrowed_fd(first, PollFlags::empty()),
    ];
    let mut len = 0usize;
    let mut pidfd_idx = None;
    let mut stdout_idx = None;
    let mut stderr_idx = None;
    if let Some(fd) = pidfd {
        pidfd_idx = Some(len);
        fds[len] = PollFd::new(fd, PollFlags::IN);
        len += 1;
    }
    if let Some(fd) = stdout {
        stdout_idx = Some(len);
        fds[len] = PollFd::new(fd, PollFlags::IN);
        len += 1;
    }
    if let Some(fd) = stderr {
        stderr_idx = Some(len);
        fds[len] = PollFd::new(fd, PollFlags::IN);
        len += 1;
    }

    let ts = timeout.map(|t| Timespec {
        tv_sec: t.as_secs() as _,
        tv_nsec: t.subsec_nanos() as _,
    });
    match poll(&mut fds[..len], ts.as_ref()) {
        Ok(_) => Ok(Some(PollReady {
            pidfd: pidfd_idx.is_some_and(|i| !fds[i].revents().is_empty()),
            stdout: stdout_idx.is_some_and(|i| !fds[i].revents().is_empty()),
            stderr: stderr_idx.is_some_and(|i| !fds[i].revents().is_empty()),
        })),
        Err(Errno::INTR) => Ok(None),
        Err(err) => Err(io::Error::from(err)),
    }
}

fn read_pipe_once<R: Read>(
    pipe: &mut R,
    stream: RuntimeExecStreamKind,
    session: &ExecSession,
    tmp: &mut [u8],
) -> io::Result<ReadStep> {
    match pipe.read(tmp) {
        Ok(0) => Ok(ReadStep::Eof),
        Ok(n) => {
            session.push_chunk(stream, &tmp[..n]);
            Ok(ReadStep::More)
        }
        Err(err) if err.kind() == ErrorKind::Interrupted => Ok(ReadStep::More),
        Err(err) => Err(err),
    }
}

fn exit_status_to_state(status: ExitStatus) -> RuntimeExecState {
    match (status.code(), status.signal()) {
        (Some(code), _) => RuntimeExecState::Exited {
            exit_code: code,
            signal: None,
        },
        (None, Some(sig)) => {
            let valid_sig = (1..=64).contains(&sig).then_some(sig);
            RuntimeExecState::Exited {
                exit_code: 128 + sig,
                signal: valid_sig,
            }
        }
        (None, None) => RuntimeExecState::Exited {
            exit_code: -1,
            signal: None,
        },
    }
}

fn failed_state(code: i32, message: impl Into<String>) -> RuntimeExecState {
    let mut message = message.into();
    message.truncate(message.floor_char_boundary(MAX_ERROR_MESSAGE_BYTES));
    RuntimeExecState::Failed { code, message }
}

fn io_errno(err: &io::Error) -> i32 {
    err.raw_os_error().map_or(ERRNO_EIO, |e| -e)
}

#[cfg(test)]
#[path = "manager_test.rs"]
mod tests;
