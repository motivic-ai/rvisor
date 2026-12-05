#![forbid(unsafe_code)]

//! Job consoles: the worker end of each warden's stdin and stdout pipes.
//!
//! One thread (`console`) polls every pipe and every attached stream without ever
//! blocking on one. It drains each stdout into that job's bounded output ring, so a
//! guest never waits on a client; an attached stream that falls behind the ring is
//! told so by a new `Start` frame. Input goes through a bounded per-job queue: when
//! the guest does not read, the queue fills and only the stream that feeds it stalls.
//! One thread rather than a reader per job: 0.36 KiB per idle job against about 12 KiB per
//! thread; their wake-up latencies overlap (`BENCHMARKS.md`).

mod event_loop;

use std::collections::VecDeque;
use std::io;
use std::net::TcpStream;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::unix::pipe::{Receiver, Sender};
use mio::{Poll, Token, Waker};
use rvisor_protocol::ExitReason;

use self::event_loop::EventLoop;
use crate::supervisor::SandboxControl;

/// Output kept per job; older bytes are dropped.
pub const RING_BYTES: usize = 1 << 20;
/// Attached streams per worker and per job.
pub const MAX_SESSIONS: usize = 1024;
pub const MAX_SESSIONS_PER_JOB: usize = 8;

/// How long an exit waits for stdout to reach end of file when something other than
/// the warden still holds the pipe open.
const DRAIN_BOUND: Duration = Duration::from_millis(250);
const DRAIN_SLACK: Duration = Duration::from_millis(100);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

const WAKER: Token = Token(3);

#[derive(Default)]
struct ConsoleInner {
    ring: VecDeque<u8>,
    end: u64,
    eof: bool,
    exit: Option<(ExitReason, i32)>,
    sessions: usize,
    winsize: Option<(u16, u16)>,
    control: Option<Weak<SandboxControl>>,
}

/// One job's output ring and exit, shared by the console thread and request handlers.
#[derive(Default)]
pub struct Console {
    inner: Mutex<ConsoleInner>,
    drained: Condvar,
    last_activity_ms: AtomicU64,
}

impl Console {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConsoleInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Up to `max_len` bytes from `offset`, and the offset they really start at.
    pub fn read(&self, offset: u64, max_len: usize) -> (u64, Vec<u8>) {
        let inner = self.lock();
        let start = inner.end - inner.ring.len() as u64;
        let from = offset.clamp(start, inner.end);
        let skip = (from - start) as usize;
        let len = (inner.ring.len() - skip).min(max_len);
        (from, inner.ring.range(skip..skip + len).copied().collect())
    }

    /// Bytes of output currently held.
    pub fn held_bytes(&self) -> usize {
        self.lock().ring.len()
    }

    #[cfg(test)]
    pub(crate) fn push_for_test(&self, bytes: &[u8]) {
        self.push(bytes);
    }

    /// Last valid non-zero window size a client sent.
    pub fn winsize(&self) -> Option<(u16, u16)> {
        self.lock().winsize
    }

    /// Wire the job's warden control handle so incoming `Resize` frames are forwarded
    /// to the warden without blocking the console event loop.
    pub fn attach_control(&self, control: &Arc<SandboxControl>) {
        let mut inner = self.lock();
        inner.control = Some(Arc::downgrade(control));
        if let Some((rows, cols)) = inner.winsize {
            control.notify_console_resize(rows, cols);
        }
    }

    /// Most recent Unix-millisecond timestamp when console stdin or stdout traffic occurred
    /// (`0` if no console I/O has been observed yet).
    pub fn last_activity_unix_ms(&self) -> u64 {
        self.last_activity_ms.load(Ordering::Acquire)
    }

    pub(crate) fn touch_activity(&self) {
        self.last_activity_ms
            .fetch_max(crate::journal::now_unix_ms(), Ordering::Release);
    }

    fn push(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.touch_activity();
        }
        let mut inner = self.lock();
        if inner.eof || inner.exit.is_some() {
            return;
        }
        inner.end += bytes.len() as u64;
        let bytes = &bytes[bytes.len().saturating_sub(RING_BYTES)..];
        let over = (inner.ring.len() + bytes.len()).saturating_sub(RING_BYTES);
        inner.ring.drain(..over);
        let need = inner.ring.len() + bytes.len();
        if need > inner.ring.capacity() {
            let grow = need.max(inner.ring.capacity() * 2).min(RING_BYTES);
            let have = inner.ring.len();
            inner.ring.reserve_exact(grow - have);
        }
        inner.ring.extend(bytes);
    }

    fn set_eof(&self) {
        self.lock().eof = true;
        self.drained.notify_all();
    }

    fn clear_eof(&self) {
        self.lock().eof = false;
    }
}

enum Cmd {
    Bind {
        console: Arc<Console>,
        stdout: Receiver,
        stdin: Sender,
    },
    Attach {
        console: Arc<Console>,
        stream: mio::net::TcpStream,
        offset: u64,
    },
    Drain {
        console: Arc<Console>,
        deadline: Instant,
    },
    Wake {
        console: Arc<Console>,
    },
    Shutdown,
}

/// Handle to the console thread.
pub struct ConsoleHub {
    waker: Waker,
    cmds: Mutex<Vec<Cmd>>,
    sessions: AtomicUsize,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Stdin for a warden: a pipe when the worker keeps consoles, else `/dev/null`.
pub(crate) fn warden_stdin(hub: Option<&Arc<ConsoleHub>>) -> Stdio {
    if hub.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    }
}

/// Stdout for a warden: a pipe when the worker keeps consoles; without them,
/// the worker's own stdout if `inherit`, else `/dev/null`.
pub(crate) fn warden_stdout(hub: Option<&Arc<ConsoleHub>>, inherit: bool) -> Stdio {
    if hub.is_some() {
        Stdio::piped()
    } else if inherit {
        Stdio::inherit()
    } else {
        Stdio::null()
    }
}

impl ConsoleHub {
    pub fn start() -> io::Result<Arc<Self>> {
        let poll = Poll::new()?;
        let hub = Arc::new(Self {
            waker: Waker::new(poll.registry(), WAKER)?,
            cmds: Mutex::new(Vec::new()),
            sessions: AtomicUsize::new(0),
            thread: Mutex::new(None),
        });
        let loop_hub = Arc::clone(&hub);
        let handle = thread::Builder::new()
            .name("console".into())
            .spawn(move || EventLoop::new(poll, loop_hub).run())?;
        *hub.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        Ok(hub)
    }

    fn send(&self, cmd: Cmd) {
        self.cmds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(cmd);
        let _ = self.waker.wake();
    }

    /// Hand a spawned warden's stdin and stdout pipes to the console thread.
    pub fn adopt(&self, child: &mut Child, console: &Arc<Console>) {
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return;
        };
        self.bind(console, Sender::from(stdin), Receiver::from(stdout));
    }

    /// Hand a job's stdin write end and stdout read end to the console thread.
    pub fn bind(&self, console: &Arc<Console>, stdin: Sender, stdout: Receiver) {
        if stdin.set_nonblocking(true).is_err() || stdout.set_nonblocking(true).is_err() {
            return;
        }
        self.send(Cmd::Bind {
            console: Arc::clone(console),
            stdout,
            stdin,
        });
    }

    /// Reserve a stream slot on `console`; `false` when the worker or the job is full.
    pub fn reserve(&self, console: &Console) -> bool {
        let mut inner = console.lock();
        if inner.sessions >= MAX_SESSIONS_PER_JOB
            || self.sessions.load(Ordering::Relaxed) >= MAX_SESSIONS
        {
            return false;
        }
        inner.sessions += 1;
        self.sessions.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Give back a slot taken with [`Self::reserve`] that never became a stream.
    pub fn release(&self, console: &Console) {
        console.lock().sessions -= 1;
        self.sessions.fetch_sub(1, Ordering::Relaxed);
    }

    /// Start relaying `console` on `stream` from `offset`, using a reserved slot.
    pub fn attach(&self, console: &Arc<Console>, stream: TcpStream, offset: u64) {
        let keepalive = socket2::TcpKeepalive::new()
            .with_time(KEEPALIVE_IDLE)
            .with_interval(KEEPALIVE_INTERVAL);
        let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive);
        let _ = stream.set_nodelay(true);
        if stream.set_nonblocking(true).is_err() {
            self.release(console);
            return;
        }
        self.send(Cmd::Attach {
            console: Arc::clone(console),
            stream: mio::net::TcpStream::from_std(stream),
            offset,
        });
    }

    /// Wait (bounded) for a job's stdout to drain to end of file.
    pub fn drain(&self, console: &Arc<Console>) {
        self.send(Cmd::Drain {
            console: Arc::clone(console),
            deadline: Instant::now() + DRAIN_BOUND,
        });
        let inner = console.lock();
        let (mut inner, _) = console
            .drained
            .wait_timeout_while(inner, DRAIN_BOUND + DRAIN_SLACK, |i| !i.eof)
            .unwrap_or_else(|e| e.into_inner());
        inner.eof = true;
        inner.ring.shrink_to_fit();
    }

    /// Record a job's final exit status on an already-drained console and wake attached
    /// streams so they send `Exit` after the last output byte.
    pub fn complete_exit(&self, console: &Arc<Console>, reason: ExitReason, code: i32) {
        console.lock().exit = Some((reason, code));
        self.send(Cmd::Wake {
            console: Arc::clone(console),
        });
    }

    /// Record a job's exit: wait (bounded) for its stdout to drain to end of file,
    /// then let attached streams send `Exit` after the last output byte.
    pub fn finish(&self, console: &Arc<Console>, reason: ExitReason, code: i32) {
        self.drain(console);
        self.complete_exit(console, reason, code);
    }

    /// Stop the console thread; pipes and streams it holds are closed.
    pub fn shutdown(&self) {
        self.send(Cmd::Shutdown);
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests;
