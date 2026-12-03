//! A sandbox's `rvisor-console/1` stream, opened by an interactive create request
//! (`POST /v1/sandboxes`) or an attach request (`GET /v1/sandboxes/<id>/attach`).
//!
//! After the `101` both directions carry frames `[type: u8][len: u32 LE][payload]`,
//! `len <= 65536`. Either side ignores a type it does not know. A server sends an empty
//! `Output` frame on a stream that carried nothing for a while (a heartbeat).

use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_protocol::ExitReason;

use crate::error::{Error, Result};

pub const CONSOLE_PROTOCOL: &str = "rvisor-console/1";
pub const MAX_FRAME_PAYLOAD: usize = 65536;

pub const FRAME_STDIN: u8 = 1;
pub const FRAME_STDIN_EOF: u8 = 2;
pub const FRAME_RESIZE: u8 = 3;
pub const FRAME_START: u8 = 16;
pub const FRAME_OUTPUT: u8 = 17;
pub const FRAME_EXIT: u8 = 18;

const FRAME_HEADER_LEN: usize = 5;

/// Options for [`crate::Client::attach_console`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AttachOptions {
    /// Output offset to start from; bytes the server no longer holds are skipped.
    pub offset: u64,
    /// Ask the server to terminate the sandbox when the stream ends without an exit.
    pub kill_on_close: bool,
    /// Declare the connection dead when no frame arrives for this long. Armed by the first
    /// heartbeat, so a server that sends none is never declared dead for being quiet.
    pub heartbeat_timeout: Option<Duration>,
}

/// How the sandbox's main process ended, as in its exit record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConsoleExit {
    pub reason: u8,
    pub code: i32,
}

impl ConsoleExit {
    /// The status a shell would report: the exit code, or 128 + the signal number.
    pub fn status(&self) -> i32 {
        match self.reason {
            r if r == ExitReason::Exited as u8 => self.code & 0xff,
            r if r == ExitReason::Signaled as u8 => 128 + (self.code & 0x7f),
            r if r == ExitReason::Killed as u8 => 137,
            _ => 1,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ConsoleEvent<'a> {
    /// Offset of the first output byte that follows.
    Start {
        offset: u64,
    },
    Output(&'a [u8]),
    /// The last event; the server closes after it.
    Exit(ConsoleExit),
}

/// Output of a sandbox from `GET /v1/sandboxes/<id>/output`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxOutput {
    /// Offset of the first byte of `data`.
    pub offset: u64,
    /// Offset to ask for next.
    pub next: u64,
    pub data: Vec<u8>,
}

/// An attached console. Reading belongs to this handle; any number of [`ConsoleWriter`]s
/// send from other threads while it blocks in [`Self::recv`].
pub struct ConsoleSession {
    reader: BufReader<TcpStream>,
    writer: ConsoleWriter,
    payload: Vec<u8>,
    heartbeat_timeout: Option<Duration>,
    armed: bool,
}

impl ConsoleSession {
    pub(crate) fn new(
        reader: BufReader<TcpStream>,
        heartbeat_timeout: Option<Duration>,
    ) -> Result<Self> {
        let stream = reader.get_ref();
        stream.set_read_timeout(None)?;
        stream.set_write_timeout(None)?;
        let writer = ConsoleWriter {
            stream: Arc::new(stream.try_clone()?),
            frame_lock: Arc::new(Mutex::new(())),
        };
        Ok(Self {
            reader,
            writer,
            payload: Vec::new(),
            heartbeat_timeout: heartbeat_timeout.filter(|t| !t.is_zero()),
            armed: false,
        })
    }

    pub fn writer(&self) -> ConsoleWriter {
        self.writer.clone()
    }

    /// Block for the next event; heartbeats are not events. A stream that ends without an
    /// exit frame is an `UnexpectedEof` transport error, and one silent past the armed
    /// heartbeat timeout a `TimedOut` one.
    pub fn recv(&mut self) -> Result<ConsoleEvent<'_>> {
        loop {
            let mut header = [0u8; FRAME_HEADER_LEN];
            self.reader
                .read_exact(&mut header)
                .map_err(|e| self.read_error(e))?;
            let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
            if len > MAX_FRAME_PAYLOAD {
                return Err(Error::Protocol(format!(
                    "console frame of {len} bytes exceeds {MAX_FRAME_PAYLOAD}"
                )));
            }
            self.payload.resize(len, 0);
            if let Err(e) = self.reader.read_exact(&mut self.payload) {
                return Err(self.read_error(e));
            }
            match header[0] {
                FRAME_START if len >= 8 => {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(&self.payload[..8]);
                    return Ok(ConsoleEvent::Start {
                        offset: u64::from_le_bytes(raw),
                    });
                }
                FRAME_EXIT if len >= 5 => {
                    let p = &self.payload;
                    return Ok(ConsoleEvent::Exit(ConsoleExit {
                        reason: p[0],
                        code: i32::from_le_bytes([p[1], p[2], p[3], p[4]]),
                    }));
                }
                FRAME_START | FRAME_EXIT => {
                    return Err(Error::Protocol(format!(
                        "console frame type {} too short ({len} bytes)",
                        header[0]
                    )));
                }
                FRAME_OUTPUT if len > 0 => break,
                FRAME_OUTPUT => self.arm()?,
                _ => {}
            }
        }
        Ok(ConsoleEvent::Output(&self.payload))
    }

    /// Whether a heartbeat has been seen, so silence now counts against the server.
    pub fn heartbeat_armed(&self) -> bool {
        self.armed
    }

    fn arm(&mut self) -> Result<()> {
        if let Some(timeout) = self.heartbeat_timeout.filter(|_| !self.armed) {
            self.reader.get_ref().set_read_timeout(Some(timeout))?;
            self.armed = true;
        }
        Ok(())
    }

    fn read_error(&self, e: io::Error) -> Error {
        match e.kind() {
            io::ErrorKind::UnexpectedEof => Error::Transport(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "console stream ended without an exit frame",
            )),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut if self.armed => {
                Error::Transport(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "no frame from the server for {:.1} s although it sends heartbeats: the connection is dead",
                        self.heartbeat_timeout.unwrap_or_default().as_secs_f64()
                    ),
                ))
            }
            _ => Error::Transport(e),
        }
    }
}

/// Send half of a [`ConsoleSession`].
#[derive(Clone)]
pub struct ConsoleWriter {
    stream: Arc<TcpStream>,
    frame_lock: Arc<Mutex<()>>,
}

impl ConsoleWriter {
    /// Bytes for the guest's stdin, sent at once.
    pub fn send_stdin(&self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(MAX_FRAME_PAYLOAD) {
            self.send_frame(FRAME_STDIN, chunk)?;
        }
        Ok(())
    }

    /// The guest reads end of file on its stdin.
    pub fn close_stdin(&self) -> Result<()> {
        self.send_frame(FRAME_STDIN_EOF, &[])
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        let mut payload = [0u8; 4];
        payload[..2].copy_from_slice(&rows.to_le_bytes());
        payload[2..].copy_from_slice(&cols.to_le_bytes());
        self.send_frame(FRAME_RESIZE, &payload)
    }

    /// Close the connection under a blocked [`ConsoleSession::recv`] or send.
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn send_frame(&self, frame_type: u8, payload: &[u8]) -> Result<()> {
        let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
        frame.push(frame_type);
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        let _guard = self.frame_lock.lock().unwrap_or_else(|e| e.into_inner());
        (&*self.stream).write_all(&frame)?;
        Ok(())
    }
}
