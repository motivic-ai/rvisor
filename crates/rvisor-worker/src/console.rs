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

use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::unix::pipe::{Receiver, Sender};
use mio::{Events, Interest, Poll, Token, Waker};
use rvisor_protocol::ExitReason;
use rvisor_protocol::console::{
    CONSOLE_EXIT, CONSOLE_FRAME_HEADER_LEN, CONSOLE_MAX_PAYLOAD, CONSOLE_OUTPUT, CONSOLE_RESIZE,
    CONSOLE_START, CONSOLE_STDIN, CONSOLE_STDIN_EOF, console_exit_payload, console_frame_header,
    parse_console_frame_header, put_console_frame,
};

use crate::supervisor::SandboxControl;

/// Output kept per job; older bytes are dropped.
pub const RING_BYTES: usize = 1 << 20;
/// Attached streams per worker and per job.
pub const MAX_SESSIONS: usize = 1024;
pub const MAX_SESSIONS_PER_JOB: usize = 8;

const STDIN_QUEUE_BYTES: usize = 64 * 1024;
const SESSION_OUT_HIGH_WATER: usize = 256 * 1024;
const TURN_BUDGET: usize = 256 * 1024;
const SCRATCH_BYTES: usize = 64 * 1024;
/// How long an exit waits for stdout to reach end of file when something other than
/// the warden still holds the pipe open.
const DRAIN_BOUND: Duration = Duration::from_millis(250);
const DRAIN_SLACK: Duration = Duration::from_millis(100);
/// How long a stream stays open after `Exit` for the peer to read it and close.
const LINGER_BOUND: Duration = Duration::from_secs(5);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// A stream that carried nothing for this long gets an empty `Output` frame, so a relay in
/// front of a client that went away writes to it, is reset, and ends the stream even while
/// it is held up writing stdin the guest does not read.
const HEARTBEAT: Duration = Duration::from_secs(2);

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

    fn push(&self, bytes: &[u8]) {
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

struct Chan {
    console: Arc<Console>,
    stdout: Option<Receiver>,
    stdin: Option<Sender>,
    bound: bool,
    queue: VecDeque<u8>,
    stdin_eof: bool,
    sessions: Vec<usize>,
}

struct Session {
    chan: usize,
    stream: mio::net::TcpStream,
    inbuf: Vec<u8>,
    out: Vec<u8>,
    out_pos: usize,
    cursor: u64,
    need_start: bool,
    exit_sent: bool,
    lingering: bool,
    stalled: bool,
    quiet: bool,
}

enum Io {
    Idle,
    More,
    Closed,
}

struct EventLoop {
    poll: Poll,
    hub: Arc<ConsoleHub>,
    chans: HashMap<usize, Chan>,
    by_console: HashMap<usize, usize>,
    sessions: HashMap<usize, Session>,
    next_id: usize,
    hot_chans: Vec<usize>,
    hot_sessions: Vec<usize>,
    draining: Vec<(Instant, usize)>,
    lingering: VecDeque<(Instant, usize)>,
    next_heartbeat: Instant,
    scratch: Vec<u8>,
}

fn stdout_token(chan: usize) -> Token {
    Token(chan << 2)
}

fn stdin_token(chan: usize) -> Token {
    Token(chan << 2 | 1)
}

fn session_token(session: usize) -> Token {
    Token(session << 2 | 2)
}

impl EventLoop {
    fn new(poll: Poll, hub: Arc<ConsoleHub>) -> Self {
        Self {
            poll,
            hub,
            chans: HashMap::new(),
            by_console: HashMap::new(),
            sessions: HashMap::new(),
            next_id: 1,
            hot_chans: Vec::new(),
            hot_sessions: Vec::new(),
            draining: Vec::new(),
            lingering: VecDeque::new(),
            next_heartbeat: Instant::now() + HEARTBEAT,
            scratch: vec![0u8; SCRATCH_BYTES],
        }
    }

    fn run(mut self) {
        let mut events = Events::with_capacity(1024);
        loop {
            let timeout = if !self.hot_chans.is_empty() || !self.hot_sessions.is_empty() {
                Some(Duration::ZERO)
            } else {
                let now = Instant::now();
                let heartbeat = (!self.sessions.is_empty()).then_some(self.next_heartbeat);
                self.draining
                    .iter()
                    .chain(self.lingering.front())
                    .map(|(at, _)| *at)
                    .chain(heartbeat)
                    .map(|at| at.saturating_duration_since(now))
                    .min()
            };
            if let Err(err) = self.poll.poll(&mut events, timeout)
                && err.kind() != ErrorKind::Interrupted
            {
                eprintln!("rvisor-worker: console poll failed: {err}");
                return;
            }
            for chan in std::mem::take(&mut self.hot_chans) {
                self.read_stdout(chan);
            }
            for session in std::mem::take(&mut self.hot_sessions) {
                self.session_input(session);
            }
            for event in &events {
                let id = event.token().0 >> 2;
                match event.token().0 & 3 {
                    0 => self.read_stdout(id),
                    1 => self.service_stdin(id),
                    2 => {
                        if event.is_writable() {
                            self.pump(id);
                        }
                        if event.is_read_closed() || event.is_error() {
                            self.hangup(id);
                        }
                        self.session_input(id);
                    }
                    _ => {
                        if !self.commands() {
                            return;
                        }
                    }
                }
            }
            self.expire_drains();
            if Instant::now() >= self.next_heartbeat {
                self.heartbeat();
            }
        }
    }

    fn commands(&mut self) -> bool {
        let cmds = std::mem::take(&mut *self.hub.cmds.lock().unwrap_or_else(|e| e.into_inner()));
        for cmd in cmds {
            match cmd {
                Cmd::Bind {
                    console,
                    mut stdout,
                    mut stdin,
                } => {
                    let id = self.chan_for(&console);
                    let registry = self.poll.registry();
                    if let Some(chan) = self.chans.get_mut(&id) {
                        if let Some(mut old_stdout) = chan.stdout.take() {
                            let _ = registry.deregister(&mut old_stdout);
                        }
                        if let Some(mut old_stdin) = chan.stdin.take() {
                            let _ = registry.deregister(&mut old_stdin);
                        }
                    }
                    if registry
                        .register(&mut stdout, stdout_token(id), Interest::READABLE)
                        .is_err()
                        || registry
                            .register(&mut stdin, stdin_token(id), Interest::WRITABLE)
                            .is_err()
                    {
                        console.set_eof();
                        self.gc(id);
                        continue;
                    }
                    console.clear_eof();
                    let chan = self.chans.get_mut(&id).expect("chan");
                    chan.stdout = Some(stdout);
                    chan.stdin = Some(stdin);
                    chan.bound = true;
                    self.read_stdout(id);
                    self.service_stdin(id);
                }
                Cmd::Attach {
                    console,
                    mut stream,
                    offset,
                } => {
                    let chan = self.chan_for(&console);
                    let id = self.next_id;
                    self.next_id += 1;
                    if self
                        .poll
                        .registry()
                        .register(
                            &mut stream,
                            session_token(id),
                            Interest::READABLE | Interest::WRITABLE,
                        )
                        .is_err()
                    {
                        self.hub.release(&console);
                        self.gc(chan);
                        continue;
                    }
                    self.chans.get_mut(&chan).expect("chan").sessions.push(id);
                    self.sessions.insert(
                        id,
                        Session {
                            chan,
                            stream,
                            inbuf: Vec::new(),
                            out: Vec::new(),
                            out_pos: 0,
                            cursor: offset,
                            need_start: true,
                            exit_sent: false,
                            lingering: false,
                            stalled: false,
                            quiet: false,
                        },
                    );
                    self.pump(id);
                    self.session_input(id);
                }
                Cmd::Drain { console, deadline } => {
                    let id = self.chan_for(&console);
                    self.read_stdout(id);
                    match self.chans.get(&id) {
                        Some(chan) if chan.stdout.is_some() => self.draining.push((deadline, id)),
                        _ => console.set_eof(),
                    }
                    self.gc(id);
                }
                Cmd::Wake { console } => {
                    if let Some(&id) = self.by_console.get(&console_key(&console)) {
                        self.pump_chan(id);
                    }
                }
                Cmd::Shutdown => return false,
            }
        }
        true
    }

    fn chan_for(&mut self, console: &Arc<Console>) -> usize {
        let key = console_key(console);
        if let Some(&id) = self.by_console.get(&key) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.by_console.insert(key, id);
        self.chans.insert(
            id,
            Chan {
                console: Arc::clone(console),
                stdout: None,
                stdin: None,
                bound: false,
                queue: VecDeque::new(),
                stdin_eof: false,
                sessions: Vec::new(),
            },
        );
        id
    }

    fn gc(&mut self, id: usize) {
        if let Some(chan) = self.chans.get(&id)
            && chan.sessions.is_empty()
            && chan.stdout.is_none()
        {
            self.by_console.remove(&console_key(&chan.console));
            self.chans.remove(&id);
        }
    }

    fn expire_drains(&mut self) {
        let now = Instant::now();
        while self.lingering.front().is_some_and(|(at, _)| *at <= now) {
            let (_, id) = self.lingering.pop_front().expect("front");
            self.close_session(id);
        }
        if self.draining.is_empty() {
            return;
        }
        let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.draining)
            .into_iter()
            .partition(|(at, _)| *at <= now);
        self.draining = rest;
        for (_, id) in due {
            self.read_stdout(id);
            self.close_pipes(id);
        }
        self.draining
            .retain(|(_, id)| self.chans.get(id).is_some_and(|chan| chan.stdout.is_some()));
    }

    fn read_stdout(&mut self, id: usize) {
        let Some(chan) = self.chans.get_mut(&id) else {
            return;
        };
        let Some(stdout) = chan.stdout.as_mut() else {
            return;
        };
        let mut budget = TURN_BUDGET;
        let mut eof = false;
        loop {
            match stdout.read(&mut self.scratch) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    chan.console.push(&self.scratch[..n]);
                    budget = budget.saturating_sub(n);
                    if budget == 0 {
                        self.hot_chans.push(id);
                        break;
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(_) => {
                    eof = true;
                    break;
                }
            }
        }
        if eof {
            self.close_pipes(id);
        }
        self.pump_chan(id);
    }

    fn close_pipes(&mut self, id: usize) {
        let Some(chan) = self.chans.get_mut(&id) else {
            return;
        };
        let registry = self.poll.registry();
        if let Some(mut stdout) = chan.stdout.take() {
            let _ = registry.deregister(&mut stdout);
        }
        if let Some(mut stdin) = chan.stdin.take() {
            let _ = registry.deregister(&mut stdin);
        }
        chan.queue.clear();
        chan.console.set_eof();
        self.service_stdin(id);
        self.pump_chan(id);
        self.gc(id);
    }

    fn pump_chan(&mut self, id: usize) {
        let Some(chan) = self.chans.get(&id) else {
            return;
        };
        for session in chan.sessions.clone() {
            self.pump(session);
        }
    }

    /// Move output from the ring to one stream until the ring is sent or the socket is full.
    fn pump(&mut self, id: usize) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let Some(chan) = self.chans.get(&session.chan) else {
            return;
        };
        let alive = loop {
            let mut added = false;
            if session.out_pos == session.out.len() {
                session.out.clear();
                session.out_pos = 0;
            }
            if !session.exit_sent && session.out.len() - session.out_pos < SESSION_OUT_HIGH_WATER {
                let inner = chan.console.lock();
                let start = inner.end - inner.ring.len() as u64;
                if session.need_start || session.cursor < start {
                    session.cursor = session.cursor.clamp(start, inner.end);
                    session.need_start = false;
                    put_console_frame(
                        &mut session.out,
                        CONSOLE_START,
                        &session.cursor.to_le_bytes(),
                    );
                    added = true;
                }
                let len = ((inner.end - session.cursor) as usize).min(CONSOLE_MAX_PAYLOAD);
                if len > 0 {
                    let skip = (session.cursor - start) as usize;
                    session
                        .out
                        .extend_from_slice(&console_frame_header(CONSOLE_OUTPUT, len));
                    session.out.extend(inner.ring.range(skip..skip + len));
                    session.cursor += len as u64;
                    added = true;
                } else if inner.eof
                    && let Some((reason, code)) = inner.exit
                {
                    put_console_frame(
                        &mut session.out,
                        CONSOLE_EXIT,
                        &console_exit_payload(reason, code),
                    );
                    session.exit_sent = true;
                    added = true;
                }
            }
            if session.out_pos < session.out.len() {
                match session.stream.write(&session.out[session.out_pos..]) {
                    Ok(0) => break false,
                    Ok(n) => {
                        session.out_pos += n;
                        session.quiet = false;
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break true,
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break false,
                }
            } else if !added {
                break true;
            }
        };
        if !alive {
            self.close_session(id);
        } else if session.exit_sent && session.out_pos == session.out.len() && !session.lingering {
            session.lingering = true;
            let _ = session.stream.shutdown(Shutdown::Write);
            self.lingering
                .push_back((Instant::now() + LINGER_BOUND, id));
        }
    }

    fn heartbeat(&mut self) {
        self.next_heartbeat = Instant::now() + HEARTBEAT;
        let quiet: Vec<usize> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.quiet && !s.exit_sent && s.out_pos == s.out.len())
            .map(|(id, _)| *id)
            .collect();
        for id in quiet {
            if let Some(session) = self.sessions.get_mut(&id) {
                put_console_frame(&mut session.out, CONSOLE_OUTPUT, &[]);
            }
            self.pump(id);
        }
        for session in self.sessions.values_mut() {
            session.quiet = true;
        }
    }

    /// The peer hung up: a stream waiting for stdin room has nothing left to wait for.
    fn hangup(&mut self, id: usize) {
        if self.sessions.get(&id).is_some_and(|s| s.stalled) {
            self.close_session(id);
        }
    }

    fn session_input(&mut self, id: usize) {
        let Some(session) = self.sessions.get(&id) else {
            return;
        };
        let chan = session.chan;
        match self.read_session(id) {
            Io::Closed => self.close_session(id),
            Io::More => self.hot_sessions.push(id),
            Io::Idle => {}
        }
        self.service_stdin(chan);
    }

    /// Read and apply frames from one stream until it has no more, stalls on a full
    /// stdin queue, or used its turn.
    fn read_session(&mut self, id: usize) -> Io {
        let Some(session) = self.sessions.get_mut(&id) else {
            return Io::Idle;
        };
        let Some(chan) = self.chans.get_mut(&session.chan) else {
            return Io::Closed;
        };
        let mut budget = TURN_BUDGET;
        loop {
            if session.exit_sent {
                session.inbuf.clear();
            } else if !apply_frames(session, chan) {
                return Io::Closed;
            }
            if session.stalled {
                return Io::Idle;
            }
            if budget == 0 {
                return Io::More;
            }
            match session.stream.read(&mut self.scratch) {
                Ok(0) => return Io::Closed,
                Ok(n) => {
                    session.inbuf.extend_from_slice(&self.scratch[..n]);
                    budget = budget.saturating_sub(n);
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => return Io::Idle,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Io::Closed,
            }
        }
    }

    /// Write queued input to the guest, close stdin after a `StdinEof`, and resume the
    /// streams that were waiting for room.
    fn service_stdin(&mut self, id: usize) {
        loop {
            let Some(chan) = self.chans.get_mut(&id) else {
                return;
            };
            let mut broken = false;
            if let Some(stdin) = chan.stdin.as_mut() {
                while !chan.queue.is_empty() {
                    match stdin.write(chan.queue.as_slices().0) {
                        Ok(0) => break,
                        Ok(n) => {
                            chan.queue.drain(..n);
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                        Err(err) if err.kind() == ErrorKind::Interrupted => {}
                        Err(_) => {
                            broken = true;
                            break;
                        }
                    }
                }
            }
            if broken || (chan.stdin_eof && chan.queue.is_empty()) {
                chan.queue.clear();
                if let Some(mut stdin) = chan.stdin.take() {
                    let _ = self.poll.registry().deregister(&mut stdin);
                }
            }
            if !chan.queue.is_empty() {
                return;
            }
            let waiting: Vec<usize> = chan
                .sessions
                .iter()
                .copied()
                .filter(|s| self.sessions.get(s).is_some_and(|s| s.stalled))
                .collect();
            if waiting.is_empty() {
                return;
            }
            for session in waiting {
                if let Some(s) = self.sessions.get_mut(&session) {
                    s.stalled = false;
                }
                match self.read_session(session) {
                    Io::Closed => self.close_session(session),
                    Io::More => self.hot_sessions.push(session),
                    Io::Idle => {}
                }
            }
        }
    }

    fn close_session(&mut self, id: usize) {
        let Some(mut session) = self.sessions.remove(&id) else {
            return;
        };
        let _ = self.poll.registry().deregister(&mut session.stream);
        if let Some(chan) = self.chans.get_mut(&session.chan) {
            chan.sessions.retain(|s| *s != id);
            self.hub.release(&chan.console);
        }
        self.gc(session.chan);
    }
}

fn console_key(console: &Arc<Console>) -> usize {
    Arc::as_ptr(console) as usize
}

/// Apply every whole frame buffered on `session`. `false` on a malformed frame.
fn apply_frames(session: &mut Session, chan: &mut Chan) -> bool {
    let mut pos = 0;
    let mut ok = true;
    while session.inbuf.len() - pos >= CONSOLE_FRAME_HEADER_LEN {
        let header: [u8; CONSOLE_FRAME_HEADER_LEN] = session.inbuf
            [pos..pos + CONSOLE_FRAME_HEADER_LEN]
            .try_into()
            .expect("header slice");
        let Ok((frame_type, len)) = parse_console_frame_header(&header) else {
            ok = false;
            break;
        };
        let body = pos + CONSOLE_FRAME_HEADER_LEN;
        if session.inbuf.len() < body + len {
            break;
        }
        let payload = &session.inbuf[body..body + len];
        let stdin_open = !chan.stdin_eof && (chan.stdin.is_some() || !chan.bound);
        match frame_type {
            CONSOLE_STDIN if stdin_open => {
                if !chan.queue.is_empty() && chan.queue.len() + len > STDIN_QUEUE_BYTES {
                    session.stalled = true;
                    break;
                }
                chan.queue.extend(payload);
            }
            CONSOLE_STDIN_EOF => chan.stdin_eof = true,
            CONSOLE_RESIZE if len == 4 => {
                let rows = u16::from_le_bytes([payload[0], payload[1]]);
                let cols = u16::from_le_bytes([payload[2], payload[3]]);
                if rows > 0 && cols > 0 {
                    let _control = {
                        let mut inner = chan.console.lock();
                        inner.winsize = Some((rows, cols));
                        let control = inner.control.as_ref().and_then(Weak::upgrade);
                        if let Some(ref control) = control {
                            control.notify_console_resize(rows, cols);
                        }
                        control
                    };
                }
            }
            _ => {}
        }
        pos = body + len;
    }
    session.inbuf.drain(..pos);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_the_last_mebibyte_with_absolute_offsets() {
        let console = Console::new();
        console.push(b"hello");
        assert_eq!(console.read(0, 100), (0, b"hello".to_vec()));
        assert_eq!(console.read(3, 1), (3, b"l".to_vec()));
        assert_eq!(console.read(99, 100), (5, Vec::new()));

        let chunk: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
        for _ in 0..5 {
            console.push(&chunk);
        }
        let end = 5 + 5 * chunk.len() as u64;
        let start = end - RING_BYTES as u64;
        let (from, data) = console.read(0, usize::MAX);
        assert_eq!(from, start);
        assert_eq!(data.len(), RING_BYTES);
        assert_eq!(data[0], chunk[((start - 5) % chunk.len() as u64) as usize]);
        assert_eq!(console.held_bytes(), RING_BYTES);
        assert!(console.lock().ring.capacity() <= RING_BYTES);

        console.push(&vec![7u8; RING_BYTES + 10]);
        let (from, data) = console.read(0, usize::MAX);
        assert_eq!(from, end + 10);
        assert!(data.iter().all(|b| *b == 7));
    }

    #[test]
    fn output_after_exit_is_not_recorded() {
        let console = Console::new();
        console.push(b"a");
        console.lock().exit = Some((ExitReason::Exited, 0));
        console.push(b"b");
        assert_eq!(console.read(0, 10), (0, b"a".to_vec()));
    }
}
