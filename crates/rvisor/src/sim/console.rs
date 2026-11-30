//! The simulator's console: `GET /v1/sandboxes/<id>/attach` (`rvisor-console/1`) in front of a
//! scripted shell that behaves like a terminal in cooked mode, and
//! `GET /v1/sandboxes/<id>/output`.
//!
//! The shell echoes what it reads, prints `sim$ ` and knows `echo TEXT`, `exit [N]`,
//! `signal N` (exit as if killed by signal N), `flood KIB` (print that much, until Ctrl-C),
//! `drop` (close the connection without an exit frame) and `silence` (send nothing more, not
//! even heartbeats, and keep the connection open). Ctrl-D on an empty line and end of
//! stdin exit 0. A resize is reported as a line of output.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_sdk::console::{
    CONSOLE_PROTOCOL, FRAME_EXIT, FRAME_OUTPUT, FRAME_RESIZE, FRAME_START, FRAME_STDIN,
    FRAME_STDIN_EOF, MAX_FRAME_PAYLOAD,
};
use rvisor_sdk::{ExitReason, JobId, SandboxExit, parse_job_id};

use super::{ParsedRequest, RawResponse, SimState, now_unix_ms};

const RING_BYTES: usize = 1 << 20;
const PROMPT: &[u8] = b"sim$ ";
const FLOOD_CHUNK: usize = 32 * 1024;

/// The last [`RING_BYTES`] of a sandbox's output, addressed by absolute offset.
#[derive(Default)]
pub(super) struct OutputRing {
    base: u64,
    data: VecDeque<u8>,
}

impl OutputRing {
    fn push(&mut self, bytes: &[u8]) {
        self.data.extend(bytes);
        let over = self.data.len().saturating_sub(RING_BYTES);
        self.data.drain(..over);
        self.base += over as u64;
    }

    fn read_from(&self, offset: u64) -> (u64, Vec<u8>) {
        let end = self.base + self.data.len() as u64;
        let start = offset.clamp(self.base, end);
        let skip = (start - self.base) as usize;
        (start, self.data.iter().skip(skip).copied().collect())
    }
}

pub(super) struct Attach {
    id: JobId,
    offset: u64,
    kill_on_close: bool,
}

fn query_u64(req: &ParsedRequest, name: &str) -> Option<u64> {
    req.query
        .as_deref()?
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == name)
        .and_then(|(_, v)| v.parse().ok())
}

fn not_found(wants_json: bool) -> RawResponse {
    RawResponse::error(
        wants_json,
        404,
        "Not Found",
        "not_found",
        "sandbox not found",
    )
}

pub(super) fn handle_attach(
    id_str: &str,
    req: &ParsedRequest,
    state: &mut SimState,
    wants_json: bool,
) -> RawResponse {
    let Some(id) = parse_job_id(id_str)
        .ok()
        .filter(|id| state.sandboxes.contains_key(id))
    else {
        return not_found(wants_json);
    };
    if !req
        .header("upgrade")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(CONSOLE_PROTOCOL))
    {
        return RawResponse::error(
            wants_json,
            400,
            "Bad Request",
            "upgrade_required",
            "attach needs `Connection: Upgrade` and `Upgrade: rvisor-console/1`",
        );
    }
    // Like a create that has returned before the scheduler placed the job.
    if state.unplaced.remove(&id) {
        return RawResponse::error(
            wants_json,
            409,
            "Conflict",
            "not_placed",
            "sandbox is not placed yet",
        );
    }
    let mut resp = RawResponse::text(101, "Switching Protocols", String::new());
    resp.attach = Some(Attach {
        id,
        offset: query_u64(req, "offset").unwrap_or(0),
        kill_on_close: query_u64(req, "kill_on_close") == Some(1),
    });
    resp
}

pub(super) fn handle_output(
    id_str: &str,
    req: &ParsedRequest,
    state: &SimState,
    wants_json: bool,
) -> RawResponse {
    let Some(id) = parse_job_id(id_str)
        .ok()
        .filter(|id| state.sandboxes.contains_key(id))
    else {
        return not_found(wants_json);
    };
    let (start, data) = state
        .consoles
        .get(&id)
        .map(|ring| ring.read_from(query_u64(req, "offset").unwrap_or(0)))
        .unwrap_or_default();
    let next = start + data.len() as u64;
    let mut resp = RawResponse::text(200, "OK", String::new());
    resp.content_type = "application/octet-stream";
    resp.body = data;
    resp.extra_headers = vec![
        ("X-Rvisor-Output-Offset", start.to_string()),
        ("X-Rvisor-Output-Next", next.to_string()),
    ];
    resp
}

fn frame(frame_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(frame_type);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

enum End {
    Exit(ExitReason, i32),
    Drop,
}

struct Session<'a> {
    id: JobId,
    state: &'a Mutex<SimState>,
    tx: SyncSender<Vec<u8>>,
    pending: VecDeque<Vec<u8>>,
    line: Vec<u8>,
    flood_left: usize,
    silent: bool,
    last_sent: Instant,
}

impl Session<'_> {
    fn output(&mut self, bytes: &[u8]) {
        if self.silent {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.consoles.entry(self.id).or_default().push(bytes);
        drop(state);
        for chunk in bytes.chunks(MAX_FRAME_PAYLOAD) {
            self.pending.push_back(frame(FRAME_OUTPUT, chunk));
        }
    }

    /// Hand pending frames to the writer without blocking; `false` when the writer is gone.
    fn flush(&mut self) -> bool {
        while let Some(buf) = self.pending.pop_front() {
            match self.tx.try_send(buf) {
                Ok(()) => self.last_sent = Instant::now(),
                Err(TrySendError::Full(buf)) => {
                    self.pending.push_front(buf);
                    break;
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        if self.pending.is_empty() && self.flood_left > 0 {
            let n = self.flood_left.min(FLOOD_CHUNK);
            self.flood_left -= n;
            let chunk: Vec<u8> = (0..n).map(|i| b'a' + (i % 26) as u8).collect();
            self.output(&chunk);
            if self.flood_left == 0 {
                self.output(b"\r\n");
                self.output(PROMPT);
            }
        }
        true
    }

    fn stdin(&mut self, bytes: &[u8]) -> Option<End> {
        for &b in bytes {
            match b {
                0x03 => {
                    self.flood_left = 0;
                    self.line.clear();
                    self.output(b"^C\r\n");
                    self.output(PROMPT);
                }
                0x04 if self.line.is_empty() => return Some(End::Exit(ExitReason::Exited, 0)),
                b'\r' | b'\n' => {
                    self.output(b"\r\n");
                    let line =
                        String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned();
                    if let Some(end) = self.run(line.trim()) {
                        return Some(end);
                    }
                    if self.flood_left == 0 {
                        self.output(PROMPT);
                    }
                }
                _ => {
                    self.line.push(b);
                    self.output(&[b]);
                }
            }
        }
        None
    }

    fn run(&mut self, line: &str) -> Option<End> {
        let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
        match cmd {
            "" => {}
            "echo" => self.output(format!("{arg}\r\n").as_bytes()),
            "exit" => return Some(End::Exit(ExitReason::Exited, arg.parse().unwrap_or(0))),
            "signal" => return Some(End::Exit(ExitReason::Signaled, arg.parse().unwrap_or(15))),
            "flood" => self.flood_left = arg.parse::<usize>().unwrap_or(1) * 1024,
            "drop" => return Some(End::Drop),
            "silence" => self.silent = true,
            other => self.output(format!("sim: {other}: command not found\r\n").as_bytes()),
        }
        None
    }

    fn frame(&mut self, frame_type: u8, payload: &[u8]) -> Option<End> {
        match frame_type {
            FRAME_STDIN => return self.stdin(payload),
            FRAME_STDIN_EOF => return Some(End::Exit(ExitReason::Exited, 0)),
            FRAME_RESIZE if payload.len() >= 4 => {
                let rows = u16::from_le_bytes([payload[0], payload[1]]);
                let cols = u16::from_le_bytes([payload[2], payload[3]]);
                self.output(format!("[resize {rows}x{cols}]\r\n").as_bytes());
            }
            _ => {}
        }
        None
    }
}

/// Take whole frames off the front of `inbuf`.
fn next_frame(inbuf: &mut Vec<u8>) -> io::Result<Option<(u8, Vec<u8>)>> {
    if inbuf.len() < 5 {
        return Ok(None);
    }
    let len = u32::from_le_bytes([inbuf[1], inbuf[2], inbuf[3], inbuf[4]]) as usize;
    if len > MAX_FRAME_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized frame",
        ));
    }
    if inbuf.len() < 5 + len {
        return Ok(None);
    }
    let frame_type = inbuf[0];
    let payload = inbuf[5..5 + len].to_vec();
    inbuf.drain(..5 + len);
    Ok(Some((frame_type, payload)))
}

pub(super) fn run_session(
    reader: &mut BufReader<TcpStream>,
    attach: Attach,
    state: &Arc<Mutex<SimState>>,
    shutdown: &AtomicBool,
) {
    let Ok(mut write_half) = reader.get_ref().try_clone() else {
        return;
    };
    let _ = write_half.set_write_timeout(Some(Duration::from_secs(30)));

    // The 101, `Start`, the replay and the prompt leave in one write, so a client must cope
    // with frames that arrive in the same read as the response head. An exited sandbox gets
    // its replay and its `Exit`.
    let (start, replay, exited) = {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        let exited = st
            .sandboxes
            .get(&attach.id)
            .is_some_and(|sb| sb.exit.is_some());
        let (start, replay) = st
            .consoles
            .entry(attach.id)
            .or_default()
            .read_from(attach.offset);
        (start, replay, exited)
    };
    let mut hello = format!(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {CONSOLE_PROTOCOL}\r\nX-Rvisor-Mode: sim\r\n\r\n"
    )
    .into_bytes();
    hello.extend(frame(FRAME_START, &start.to_le_bytes()));
    for chunk in replay.chunks(MAX_FRAME_PAYLOAD) {
        hello.extend(frame(FRAME_OUTPUT, chunk));
    }

    let (tx, rx) = sync_channel::<Vec<u8>>(4);
    let writer = thread::spawn(move || {
        for buf in rx {
            if write_half.write_all(&buf).is_err() {
                break;
            }
        }
    });

    let mut session = Session {
        id: attach.id,
        state,
        tx,
        pending: VecDeque::from([hello]),
        line: Vec::new(),
        flood_left: 0,
        silent: false,
        last_sent: Instant::now(),
    };
    let heartbeat = state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .console_heartbeat;
    if !exited {
        session.output(PROMPT);
    }

    let mut inbuf = Vec::new();
    let mut scratch = [0u8; 8192];
    let end = 'session: loop {
        if shutdown.load(Ordering::Acquire) || !session.flush() {
            break None;
        }
        let exited_elsewhere = state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sandboxes
            .get(&attach.id)
            .and_then(|sb| sb.exit.clone());
        if let Some(exit) = exited_elsewhere {
            break Some(End::Exit(exit.reason, exit.exit_code));
        }
        if !heartbeat.is_zero()
            && !session.silent
            && session.pending.is_empty()
            && session.last_sent.elapsed() >= heartbeat
        {
            session.pending.push_back(frame(FRAME_OUTPUT, &[]));
        }
        let busy = !session.pending.is_empty() || session.flood_left > 0;
        let idle = if heartbeat.is_zero() {
            Duration::from_millis(100)
        } else {
            heartbeat.min(Duration::from_millis(100))
        };
        let wait = if busy { Duration::from_millis(2) } else { idle };
        let _ = reader.get_ref().set_read_timeout(Some(wait));
        match reader.read(&mut scratch) {
            Ok(0) => break None,
            Ok(n) => inbuf.extend_from_slice(&scratch[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break None,
        }
        loop {
            match next_frame(&mut inbuf) {
                Ok(Some((frame_type, payload))) => {
                    if let Some(end) = session.frame(frame_type, &payload) {
                        break 'session Some(end);
                    }
                }
                Ok(None) => break,
                Err(_) => break 'session None,
            }
        }
    };

    let Session {
        tx, mut pending, ..
    } = session;
    // The exit is on record before its frame leaves, so a terminate that follows the frame
    // finds the sandbox already exited.
    match end {
        Some(End::Exit(reason, code)) => {
            record_exit(state, attach.id, reason, code);
            let mut payload = vec![reason as u8];
            payload.extend_from_slice(&code.to_le_bytes());
            pending.push_back(frame(FRAME_EXIT, &payload));
        }
        Some(End::Drop) => pending.clear(),
        None => {}
    }
    for buf in pending {
        if tx.send(buf).is_err() {
            break;
        }
    }
    drop(tx);
    let _ = writer.join();
    let _ = reader.get_ref().shutdown(Shutdown::Both);

    if attach.kill_on_close && record_exit(state, attach.id, ExitReason::Killed, 9) {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.kill_on_close_kills += 1;
    }
}

/// Record the sandbox's exit unless it has one; `true` when this call recorded it.
fn record_exit(state: &Mutex<SimState>, id: JobId, reason: ExitReason, exit_code: i32) -> bool {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sb) = st.sandboxes.get_mut(&id).filter(|sb| sb.exit.is_none()) else {
        return false;
    };
    sb.state = "exited".to_owned();
    sb.exit = Some(SandboxExit {
        reason,
        exit_code,
        exited_at_unix_ms: now_unix_ms(),
        exit_count: 1,
    });
    true
}
