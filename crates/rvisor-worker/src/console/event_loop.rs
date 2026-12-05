use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use mio::unix::pipe::{Receiver, Sender};
use mio::{Events, Interest, Poll, Token};
use rvisor_protocol::console::{
    CONSOLE_EXIT, CONSOLE_FRAME_HEADER_LEN, CONSOLE_MAX_PAYLOAD, CONSOLE_OUTPUT, CONSOLE_RESIZE,
    CONSOLE_START, CONSOLE_STDIN, CONSOLE_STDIN_EOF, console_exit_payload, console_frame_header,
    parse_console_frame_header, put_console_frame,
};

use super::{Cmd, Console, ConsoleHub};

const STDIN_QUEUE_BYTES: usize = 64 * 1024;
const SESSION_OUT_HIGH_WATER: usize = 256 * 1024;
const TURN_BUDGET: usize = 256 * 1024;
const SCRATCH_BYTES: usize = 64 * 1024;
/// How long a stream stays open after `Exit` for the peer to read it and close.
const LINGER_BOUND: Duration = Duration::from_secs(5);
/// A stream that carried nothing for this long gets an empty `Output` frame, so a relay in
/// front of a client that went away writes to it, is reset, and ends the stream even while
/// it is held up writing stdin the guest does not read.
const HEARTBEAT: Duration = Duration::from_secs(2);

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

pub(super) struct EventLoop {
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
    pub(super) fn new(poll: Poll, hub: Arc<ConsoleHub>) -> Self {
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

    pub(super) fn run(mut self) {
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
                            chan.console.touch_activity();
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
                if !payload.is_empty() {
                    chan.console.touch_activity();
                }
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
