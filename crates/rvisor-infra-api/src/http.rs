//! Zero-dependency HTTP/1.1 server, request parser, and response serializer.
//!
//! Supports persistent `Connection: keep-alive` (including pipelined requests),
//! `Connection: close`, `Content-Length` and strict RFC 9112 chunked request
//! bodies, strict header/body size limits (`431` / `413`), per-request read
//! deadlines (`408`) against slowloris stalls, and prompt shutdown without
//! hanging on idle or partially-received sockets.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::console::ConsoleUpgrade;
use crate::json::{JsonObject, JsonValue};

pub(crate) const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;
pub(crate) const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
pub(crate) const MAX_HEADER_COUNT: usize = 128;
pub(crate) const MAX_TOTAL_HEADER_BYTES: usize = 64 * 1024;
pub(crate) const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

pub(crate) const DEFAULT_REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(10);

const READ_BUF_CAPACITY: usize = 8 * 1024;
const MAX_INITIAL_BODY_ALLOC: usize = 64 * 1024;
const IDLE_READ_POLL: Duration = Duration::from_millis(50);
const IDLE_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(30);
const ACTIVE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const LINGER_CLOSE_TIMEOUT: Duration = Duration::from_millis(15);
const LINGER_CLOSE_MAX_BYTES: usize = 64 * 1024;

/// Parsed HTTP/1.x request.
#[derive(Clone, Debug)]
pub(crate) struct HttpRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: Option<String>,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
    pub(crate) keep_alive: bool,
}

impl HttpRequest {
    /// Iterate over all header values matching `name` (ASCII case-insensitive).
    pub(crate) fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Look up a query parameter by exact key (returns the last occurrence if repeated).
    pub(crate) fn query_param(&self, key: &str) -> Option<&str> {
        let q = self.query.as_deref()?;
        let mut found = None;
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if k == key {
                found = Some(v);
            }
        }
        found
    }

    /// Determine whether the caller prefers a JSON response per Issue #4 content negotiation:
    /// any `Content-Type` header contains `application/json`, any `Accept` header contains
    /// `application/json`, OR the trimmed request body starts with `{`.
    pub(crate) fn wants_json(&self) -> bool {
        if self.headers.iter().any(|(k, v)| {
            (k.eq_ignore_ascii_case("content-type") || k.eq_ignore_ascii_case("accept"))
                && contains_application_json(v)
        }) {
            return true;
        }
        self.body
            .iter()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|&b| b == b'{')
    }
}

fn contains_application_json(header_val: &str) -> bool {
    header_val.to_ascii_lowercase().contains("application/json")
}

/// Outbound HTTP/1.1 response.
#[derive(Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) reason: &'static str,
    pub(crate) content_type: &'static str,
    pub(crate) extra_headers: Vec<(&'static str, Cow<'static, str>)>,
    pub(crate) body: Vec<u8>,
    /// Set on a `101`: after the head the connection leaves HTTP and is handed back to
    /// the caller of [`serve_connection`] with this.
    pub(crate) upgrade: Option<Box<ConsoleUpgrade>>,
}

impl HttpResponse {
    pub(crate) fn json(status: u16, reason: &'static str, value: &JsonValue) -> Self {
        let mut s = value.to_json_string();
        s.push('\n');
        Self {
            status,
            reason,
            content_type: "application/json",
            extra_headers: Vec::new(),
            body: s.into_bytes(),
            upgrade: None,
        }
    }

    pub(crate) fn text(status: u16, reason: &'static str, body: String) -> Self {
        Self::bytes(
            status,
            reason,
            "text/plain; charset=utf-8",
            body.into_bytes(),
        )
    }

    pub(crate) fn bytes(
        status: u16,
        reason: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> Self {
        Self {
            status,
            reason,
            content_type,
            extra_headers: Vec::new(),
            body,
            upgrade: None,
        }
    }

    pub(crate) fn switching_protocols(protocol: &'static str, upgrade: ConsoleUpgrade) -> Self {
        Self {
            upgrade: Some(Box::new(upgrade)),
            ..Self::bytes(101, "Switching Protocols", "", Vec::new())
        }
        .with_header("Connection", "Upgrade")
        .with_header("Upgrade", protocol)
    }

    pub(crate) fn with_header(
        mut self,
        name: &'static str,
        value: impl Into<Cow<'static, str>>,
    ) -> Self {
        self.extra_headers.push((name, value.into()));
        self
    }

    pub(crate) fn error(
        wants_json: bool,
        status: u16,
        reason: &'static str,
        code: &str,
        message: &str,
    ) -> Self {
        if wants_json {
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from(code));
            obj.insert("message".into(), JsonValue::from(message));
            Self::json(status, reason, &JsonValue::Object(obj))
        } else {
            Self::text(status, reason, format!("error={code}\nmessage={message}\n"))
        }
    }
}

/// Framing of a request body after headers have been parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyFraming {
    None,
    ContentLength(u64),
    Chunked,
}

/// Disposition returned by a streaming route handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamDisposition {
    /// Keep the connection alive when the body reached framing EOF and the client asked for
    /// keep-alive; otherwise close cleanly.
    KeepAliveIfEof,
    /// Send `Connection: close`, flush, shut down the write half, and close without draining
    /// the remaining request body.
    Close,
}

/// Transport/framing error recorded by [`StreamingBody`] during reads.
#[derive(Debug, Clone)]
pub(crate) enum StreamBodyError {
    Truncated(String),
    BadRequest(String),
    HeadersTooLarge(String),
    TimedOut,
    Shutdown,
    Io,
}

/// Error returned by [`StreamingBody::finish_within`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamFinishError {
    TooLarge,
    Stream,
}

enum StreamState {
    Done,
    ContentLength { remaining: u64, total: u64 },
    ChunkedNeedSize,
    ChunkedData { remaining: u64 },
}

/// Incremental, unbuffered HTTP/1.1 request body reader (`Content-Length` or strict RFC 9112
/// `Transfer-Encoding: chunked`).
pub(crate) struct StreamingBody<'a> {
    reader: &'a mut BufReader<TcpStream>,
    framing: BodyFraming,
    state: StreamState,
    expect_continue: bool,
    stop: &'a AtomicBool,
    idle_timeout: Duration,
    wire_bytes_read: u64,
    error: Option<StreamBodyError>,
}

impl<'a> StreamingBody<'a> {
    fn new(
        reader: &'a mut BufReader<TcpStream>,
        framing: BodyFraming,
        expect_continue: bool,
        stop: &'a AtomicBool,
        idle_timeout: Duration,
    ) -> Self {
        let state = match framing {
            BodyFraming::None | BodyFraming::ContentLength(0) => StreamState::Done,
            BodyFraming::ContentLength(total) => StreamState::ContentLength {
                remaining: total,
                total,
            },
            BodyFraming::Chunked => StreamState::ChunkedNeedSize,
        };
        Self {
            reader,
            framing,
            state,
            expect_continue,
            stop,
            idle_timeout,
            wire_bytes_read: 0,
            error: None,
        }
    }

    pub(crate) fn framing(&self) -> BodyFraming {
        self.framing
    }

    pub(crate) fn wire_bytes_read(&self) -> u64 {
        self.wire_bytes_read
    }

    pub(crate) fn is_eof(&self) -> bool {
        matches!(self.state, StreamState::Done) && self.error.is_none()
    }

    pub(crate) fn take_error(&mut self) -> Option<StreamBodyError> {
        self.error.take()
    }

    /// Consume any unread trailing bytes (e.g. tar record zero-padding or the final chunked
    /// `0\r\n\r\n` terminator) up to `max_wire_bytes` total decoded bytes so truncated bodies and
    /// oversized trailing data are detected without buffering.
    pub(crate) fn finish_within(&mut self, max_wire_bytes: u64) -> Result<(), StreamFinishError> {
        let mut scratch = [0u8; 4096];
        while !matches!(self.state, StreamState::Done) {
            if self.error.is_some() {
                return Err(StreamFinishError::Stream);
            }
            match self.read(&mut scratch) {
                Ok(0) => break,
                Ok(_) => {
                    if self.wire_bytes_read > max_wire_bytes {
                        return Err(StreamFinishError::TooLarge);
                    }
                }
                Err(_) => return Err(StreamFinishError::Stream),
            }
        }
        if self.error.is_some() {
            return Err(StreamFinishError::Stream);
        }
        Ok(())
    }

    fn fail(&mut self, err: StreamBodyError, kind: ErrorKind, msg: &str) -> io::Error {
        self.error = Some(err);
        io::Error::new(kind, msg.to_owned())
    }
}

impl Read for StreamingBody<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.error.is_some() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "HTTP streaming body already failed",
            ));
        }
        if self.expect_continue {
            self.expect_continue = false;
            if write_all_retry(self.reader.get_mut(), b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
                return Err(self.fail(
                    StreamBodyError::Io,
                    ErrorKind::BrokenPipe,
                    "failed to send 100 Continue",
                ));
            }
        }

        let deadline = Instant::now() + self.idle_timeout;

        loop {
            match self.state {
                StreamState::Done => return Ok(0),
                StreamState::ContentLength { remaining, total } => {
                    if remaining == 0 {
                        self.state = StreamState::Done;
                        return Ok(0);
                    }
                    if self.stop.load(Ordering::Acquire) {
                        return Err(self.fail(
                            StreamBodyError::Shutdown,
                            ErrorKind::Interrupted,
                            "server shutting down",
                        ));
                    }
                    if Instant::now() >= deadline {
                        return Err(self.fail(
                            StreamBodyError::TimedOut,
                            ErrorKind::TimedOut,
                            "timed out reading HTTP request body",
                        ));
                    }
                    let to_read =
                        usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
                    match self.reader.read(&mut buf[..to_read]) {
                        Ok(0) => {
                            let msg = format!(
                                "truncated HTTP request body (expected {total} bytes, {remaining} remaining)"
                            );
                            return Err(self.fail(
                                StreamBodyError::Truncated(msg.clone()),
                                ErrorKind::UnexpectedEof,
                                &msg,
                            ));
                        }
                        Ok(n) => {
                            let new_rem = remaining - (n as u64);
                            self.wire_bytes_read = self.wire_bytes_read.saturating_add(n as u64);
                            self.state = if new_rem == 0 {
                                StreamState::Done
                            } else {
                                StreamState::ContentLength {
                                    remaining: new_rem,
                                    total,
                                }
                            };
                            return Ok(n);
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e)
                            if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                        {
                            continue;
                        }
                        Err(e) => {
                            self.error = Some(StreamBodyError::Io);
                            return Err(e);
                        }
                    }
                }
                StreamState::ChunkedNeedSize => {
                    let mut line = Vec::with_capacity(64);
                    let n = match read_line_limited(
                        self.reader,
                        &mut line,
                        MAX_HEADER_LINE_BYTES,
                        self.stop,
                        deadline,
                    ) {
                        Ok(0) | Err(LineReadError::UnexpectedEof) => {
                            let msg = "unexpected EOF while reading chunk size".to_owned();
                            return Err(self.fail(
                                StreamBodyError::Truncated(msg.clone()),
                                ErrorKind::UnexpectedEof,
                                &msg,
                            ));
                        }
                        Ok(n) => n,
                        Err(LineReadError::TooLong) => {
                            let msg = "chunk size line exceeded maximum length".to_owned();
                            return Err(self.fail(
                                StreamBodyError::BadRequest(msg.clone()),
                                ErrorKind::InvalidData,
                                &msg,
                            ));
                        }
                        Err(LineReadError::TimedOut) => {
                            return Err(self.fail(
                                StreamBodyError::TimedOut,
                                ErrorKind::TimedOut,
                                "timed out reading chunk size",
                            ));
                        }
                        Err(LineReadError::Shutdown) => {
                            return Err(self.fail(
                                StreamBodyError::Shutdown,
                                ErrorKind::Interrupted,
                                "server shutting down",
                            ));
                        }
                        Err(LineReadError::Io) => {
                            return Err(self.fail(
                                StreamBodyError::Io,
                                ErrorKind::BrokenPipe,
                                "socket read error",
                            ));
                        }
                    };
                    let _ = n;
                    let Some(raw_size_line) = strip_strict_crlf(&line) else {
                        let msg = "chunk size line must be terminated by CRLF without embedded CR"
                            .to_owned();
                        return Err(self.fail(
                            StreamBodyError::BadRequest(msg.clone()),
                            ErrorKind::InvalidData,
                            &msg,
                        ));
                    };
                    let Ok(size_line) = std::str::from_utf8(raw_size_line) else {
                        let msg = "non-UTF-8 chunk size line".to_owned();
                        return Err(self.fail(
                            StreamBodyError::BadRequest(msg.clone()),
                            ErrorKind::InvalidData,
                            &msg,
                        ));
                    };
                    let (hex_part, ext_opt) = match size_line.split_once(';') {
                        Some((h, ext)) => (h, Some(ext)),
                        None => (size_line, None),
                    };
                    if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                        let msg = format!("invalid chunk size `{hex_part}`");
                        return Err(self.fail(
                            StreamBodyError::BadRequest(msg.clone()),
                            ErrorKind::InvalidData,
                            &msg,
                        ));
                    }
                    if let Some(ext) = ext_opt
                        && let Err(BodyReadError::BadRequest(msg)) = validate_chunk_extension(ext)
                    {
                        return Err(self.fail(
                            StreamBodyError::BadRequest(msg.clone()),
                            ErrorKind::InvalidData,
                            &msg,
                        ));
                    }
                    let Ok(chunk_len) = u64::from_str_radix(hex_part, 16) else {
                        let msg = "chunk size overflow".to_owned();
                        return Err(self.fail(
                            StreamBodyError::BadRequest(msg.clone()),
                            ErrorKind::InvalidData,
                            &msg,
                        ));
                    };

                    if chunk_len == 0 {
                        let mut trailers = 0usize;
                        let mut trailer_bytes = 0usize;
                        loop {
                            line.clear();
                            let tn = match read_line_limited(
                                self.reader,
                                &mut line,
                                MAX_HEADER_LINE_BYTES,
                                self.stop,
                                deadline,
                            ) {
                                Ok(0) | Err(LineReadError::UnexpectedEof) => {
                                    let msg =
                                        "unexpected EOF while reading chunk trailer terminator"
                                            .to_owned();
                                    return Err(self.fail(
                                        StreamBodyError::Truncated(msg.clone()),
                                        ErrorKind::UnexpectedEof,
                                        &msg,
                                    ));
                                }
                                Ok(tn) => tn,
                                Err(LineReadError::TooLong) => {
                                    let msg =
                                        "chunk trailer line exceeded maximum length".to_owned();
                                    return Err(self.fail(
                                        StreamBodyError::HeadersTooLarge(msg.clone()),
                                        ErrorKind::InvalidData,
                                        &msg,
                                    ));
                                }
                                Err(LineReadError::TimedOut) => {
                                    return Err(self.fail(
                                        StreamBodyError::TimedOut,
                                        ErrorKind::TimedOut,
                                        "timed out reading chunk trailer",
                                    ));
                                }
                                Err(LineReadError::Shutdown) => {
                                    return Err(self.fail(
                                        StreamBodyError::Shutdown,
                                        ErrorKind::Interrupted,
                                        "server shutting down",
                                    ));
                                }
                                Err(LineReadError::Io) => {
                                    return Err(self.fail(
                                        StreamBodyError::Io,
                                        ErrorKind::BrokenPipe,
                                        "socket read error",
                                    ));
                                }
                            };
                            trailer_bytes = trailer_bytes.saturating_add(tn);
                            if trailer_bytes > MAX_TOTAL_HEADER_BYTES {
                                let msg = format!(
                                    "chunk trailers exceeded maximum {MAX_TOTAL_HEADER_BYTES} bytes"
                                );
                                return Err(self.fail(
                                    StreamBodyError::HeadersTooLarge(msg.clone()),
                                    ErrorKind::InvalidData,
                                    &msg,
                                ));
                            }
                            let Some(trimmed) = strip_strict_crlf(&line) else {
                                let msg = "chunk trailer line must be terminated by CRLF without embedded CR"
                                    .to_owned();
                                return Err(self.fail(
                                    StreamBodyError::BadRequest(msg.clone()),
                                    ErrorKind::InvalidData,
                                    &msg,
                                ));
                            };
                            if trimmed.is_empty() {
                                break;
                            }
                            trailers += 1;
                            if trailers > MAX_HEADER_COUNT {
                                let msg = format!(
                                    "chunk trailer count exceeded maximum of {MAX_HEADER_COUNT}"
                                );
                                return Err(self.fail(
                                    StreamBodyError::HeadersTooLarge(msg.clone()),
                                    ErrorKind::InvalidData,
                                    &msg,
                                ));
                            }
                            if let Err(msg) = parse_header_line(trimmed) {
                                return Err(self.fail(
                                    StreamBodyError::BadRequest(msg.clone()),
                                    ErrorKind::InvalidData,
                                    &msg,
                                ));
                            }
                        }
                        self.state = StreamState::Done;
                        return Ok(0);
                    }

                    self.state = StreamState::ChunkedData {
                        remaining: chunk_len,
                    };
                }
                StreamState::ChunkedData { remaining } => {
                    if self.stop.load(Ordering::Acquire) {
                        return Err(self.fail(
                            StreamBodyError::Shutdown,
                            ErrorKind::Interrupted,
                            "server shutting down",
                        ));
                    }
                    if Instant::now() >= deadline {
                        return Err(self.fail(
                            StreamBodyError::TimedOut,
                            ErrorKind::TimedOut,
                            "timed out reading chunk payload",
                        ));
                    }
                    let to_read =
                        usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
                    match self.reader.read(&mut buf[..to_read]) {
                        Ok(0) => {
                            let msg = format!(
                                "truncated chunk payload ({remaining} bytes remaining in chunk)"
                            );
                            return Err(self.fail(
                                StreamBodyError::Truncated(msg.clone()),
                                ErrorKind::UnexpectedEof,
                                &msg,
                            ));
                        }
                        Ok(n) => {
                            let new_rem = remaining - (n as u64);
                            self.wire_bytes_read = self.wire_bytes_read.saturating_add(n as u64);
                            if new_rem == 0 {
                                let mut crlf = [0u8; 2];
                                for byte in &mut crlf {
                                    match read_exact_byte(self.reader, byte, self.stop, deadline) {
                                        Ok(()) => {}
                                        Err(BodyReadError::BadRequest(msg)) => {
                                            return Err(self.fail(
                                                StreamBodyError::Truncated(msg.clone()),
                                                ErrorKind::UnexpectedEof,
                                                &msg,
                                            ));
                                        }
                                        Err(BodyReadError::TimedOut) => {
                                            return Err(self.fail(
                                                StreamBodyError::TimedOut,
                                                ErrorKind::TimedOut,
                                                "timed out reading chunk CRLF",
                                            ));
                                        }
                                        Err(BodyReadError::Shutdown) => {
                                            return Err(self.fail(
                                                StreamBodyError::Shutdown,
                                                ErrorKind::Interrupted,
                                                "server shutting down",
                                            ));
                                        }
                                        Err(_) => {
                                            return Err(self.fail(
                                                StreamBodyError::Io,
                                                ErrorKind::BrokenPipe,
                                                "socket read error",
                                            ));
                                        }
                                    }
                                }
                                if crlf != *b"\r\n" {
                                    let msg = "chunk payload must be terminated by CRLF".to_owned();
                                    return Err(self.fail(
                                        StreamBodyError::BadRequest(msg.clone()),
                                        ErrorKind::InvalidData,
                                        &msg,
                                    ));
                                }
                                self.state = StreamState::ChunkedNeedSize;
                            } else {
                                self.state = StreamState::ChunkedData { remaining: new_rem };
                            }
                            return Ok(n);
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e)
                            if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                        {
                            continue;
                        }
                        Err(e) => {
                            self.error = Some(StreamBodyError::Io);
                            return Err(e);
                        }
                    }
                }
            }
        }
    }
}

/// Serve a single TCP connection over HTTP/1.1 until `Connection: close`, EOF,
/// parse/timeout error, idle timeout, or `stop` is signaled.
///
/// Routes for which `should_stream` returns `true` are dispatched directly to `stream_handler`
/// after headers are parsed, without buffering the request body or applying
/// [`MAX_REQUEST_BODY_BYTES`]. All other routes use the bounded buffered path unchanged.
///
/// After a `101` response the connection is returned with its upgrade and the bytes
/// already read past the request head, which belong to the new protocol.
pub(crate) fn serve_connection<F, P, S>(
    stream: TcpStream,
    stop: &AtomicBool,
    request_read_timeout: Duration,
    mut handler: F,
    should_stream: P,
    mut stream_handler: S,
) -> Option<(Box<ConsoleUpgrade>, TcpStream, Vec<u8>)>
where
    F: FnMut(&HttpRequest) -> HttpResponse,
    P: Fn(&HttpRequest) -> bool,
    S: FnMut(&HttpRequest, &mut StreamingBody<'_>) -> Option<(HttpResponse, StreamDisposition)>,
{
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(ACTIVE_WRITE_TIMEOUT));
    // Keep socket read timeout permanently at `IDLE_READ_POLL` so both idle
    // keep-alive waits AND active header/body reads wake promptly for shutdown
    // and enforce a strict overall per-request deadline against slowloris stalls.
    if stream.set_read_timeout(Some(IDLE_READ_POLL)).is_err() {
        return None;
    }
    let mut reader = BufReader::with_capacity(READ_BUF_CAPACITY, stream);

    loop {
        let head = match read_request_head(&mut reader, stop, request_read_timeout) {
            HeadOutcome::Head(h) => h,
            HeadOutcome::Reject(r) => {
                let resp =
                    HttpResponse::error(r.wants_json, r.status, r.reason, r.code, &r.message);
                let _ = write_response(reader.get_mut(), &resp, false, false);
                return None;
            }
            HeadOutcome::Eof | HeadOutcome::Shutdown | HeadOutcome::Io => return None,
        };

        if should_stream(&head.req) {
            let is_head = head.req.method == "HEAD";
            let (resp, disposition, body_eof) = {
                let mut body = StreamingBody::new(
                    &mut reader,
                    head.framing,
                    head.expect_continue,
                    stop,
                    request_read_timeout,
                );
                let (resp, disposition) = stream_handler(&head.req, &mut body)?;
                (resp, disposition, body.is_eof())
            };
            let keep_alive = disposition == StreamDisposition::KeepAliveIfEof
                && body_eof
                && head.req.keep_alive
                && !stop.load(Ordering::Acquire);
            if write_response(reader.get_mut(), &resp, keep_alive, is_head).is_err() {
                return None;
            }
            if !keep_alive {
                lingering_close(&mut reader, !body_eof);
                return None;
            }
            continue;
        }

        match finish_buffered_request(&mut reader, head, stop) {
            ReadOutcome::Request(req) => {
                let is_head = req.method == "HEAD";
                let keep_alive = req.keep_alive && !stop.load(Ordering::Acquire);
                let mut resp = handler(&req);
                if let Some(upgrade) = resp.upgrade.take() {
                    if write_upgrade_head(reader.get_mut(), &resp).is_err() {
                        // The relay owns kill_on_close and the slot even if the client
                        // disconnected while we were preparing the 101 response.
                        let _ = reader.get_mut().shutdown(Shutdown::Both);
                    }
                    let buffered = reader.buffer().to_vec();
                    return Some((upgrade, reader.into_inner(), buffered));
                }
                if write_response(reader.get_mut(), &resp, keep_alive, is_head).is_err() {
                    return None;
                }
                if !keep_alive {
                    return None;
                }
            }
            ReadOutcome::Reject(r) => {
                let resp =
                    HttpResponse::error(r.wants_json, r.status, r.reason, r.code, &r.message);
                let _ = write_response(reader.get_mut(), &resp, false, false);
                return None;
            }
            ReadOutcome::Shutdown | ReadOutcome::Io => return None,
        }
    }
}

/// Half-close the write side after sending a `Connection: close` error response and, when unread
/// request bytes may still be in flight, discard at most a tiny bounded window so a peer reading
/// the error response concurrently receives the full response + FIN before `close(fd)`.
fn lingering_close(reader: &mut BufReader<TcpStream>, has_unread_body: bool) {
    let _ = reader.get_mut().shutdown(Shutdown::Write);
    if !has_unread_body {
        return;
    }
    let _ = reader
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(5)));
    let deadline = Instant::now() + LINGER_CLOSE_TIMEOUT;
    let mut drained = 0usize;
    let mut discard = [0u8; 4096];
    while drained < LINGER_CLOSE_MAX_BYTES && Instant::now() < deadline {
        match reader.read(&mut discard) {
            Ok(0) => break,
            Ok(n) => drained += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            Err(_) => break,
        }
    }
}

fn write_upgrade_head<W: Write>(writer: &mut W, resp: &HttpResponse) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, resp.reason);
    let mut has_binary_version = false;
    for (name, value) in &resp.extra_headers {
        if name.eq_ignore_ascii_case("x-rvisor-binary-version") {
            has_binary_version = true;
        }
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if !has_binary_version {
        let _ = write!(
            head,
            "X-Rvisor-Binary-Version: {}\r\n",
            rvisor_protocol::BINARY_VERSION_TAG
        );
    }
    head.push_str("\r\n");
    write_all_retry(writer, head.as_bytes())?;
    writer.flush()
}

struct RejectInfo {
    status: u16,
    reason: &'static str,
    code: &'static str,
    message: String,
    wants_json: bool,
}

impl RejectInfo {
    fn new(
        status: u16,
        reason: &'static str,
        code: &'static str,
        message: impl Into<String>,
        wants_json: bool,
    ) -> Self {
        Self {
            status,
            reason,
            code,
            message: message.into(),
            wants_json,
        }
    }
}

struct ParsedHead {
    req: HttpRequest,
    framing: BodyFraming,
    expect_continue: bool,
    wants_json_from_hdrs: bool,
    deadline: Instant,
}

enum HeadOutcome {
    Head(ParsedHead),
    Reject(RejectInfo),
    Eof,
    Shutdown,
    Io,
}

enum ReadOutcome {
    Request(HttpRequest),
    Reject(RejectInfo),
    Shutdown,
    Io,
}

enum LineReadError {
    TooLong,
    UnexpectedEof,
    TimedOut,
    Shutdown,
    Io,
}

fn read_request_head(
    reader: &mut BufReader<TcpStream>,
    stop: &AtomicBool,
    request_read_timeout: Duration,
) -> HeadOutcome {
    // Wait for the first byte of the next request with `IDLE_READ_POLL` so
    // idle keep-alive connections exit promptly when shutdown is requested.
    // Note: if a pipelined request is already buffered inside `BufReader`,
    // `fill_buf()` returns those bytes immediately without issuing a syscall.
    let idle_start = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) {
            return HeadOutcome::Shutdown;
        }
        match reader.fill_buf() {
            Ok(buf) if !buf.is_empty() => break,
            Ok(_) => return HeadOutcome::Eof,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) || idle_start.elapsed() >= IDLE_KEEPALIVE_TIMEOUT {
                    return HeadOutcome::Shutdown;
                }
                continue;
            }
            Err(_) => return HeadOutcome::Io,
        }
    }

    // Overall deadline covering the entire buffered request (request line + headers + body),
    // or the request line + headers for a streaming request.
    let deadline = Instant::now() + request_read_timeout;

    let mut line = Vec::with_capacity(128);
    let first_len =
        match read_line_limited(reader, &mut line, MAX_REQUEST_LINE_BYTES, stop, deadline) {
            Ok(0) => return HeadOutcome::Eof,
            Ok(n) => n,
            Err(LineReadError::TooLong) => {
                return HeadOutcome::Reject(RejectInfo::new(
                    431,
                    "Request Header Fields Too Large",
                    "headers_too_large",
                    format!("request line exceeded {MAX_REQUEST_LINE_BYTES} bytes"),
                    true,
                ));
            }
            Err(LineReadError::UnexpectedEof) => {
                return HeadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    "unexpected EOF while reading HTTP request line",
                    false,
                ));
            }
            Err(LineReadError::TimedOut) => {
                return HeadOutcome::Reject(RejectInfo::new(
                    408,
                    "Request Timeout",
                    "request_timeout",
                    "timed out waiting for HTTP request line",
                    false,
                ));
            }
            Err(LineReadError::Shutdown) => return HeadOutcome::Shutdown,
            Err(LineReadError::Io) => return HeadOutcome::Io,
        };

    let req_line = match strip_line_ending(&line) {
        Some(l) => l,
        None => {
            return HeadOutcome::Reject(RejectInfo::new(
                400,
                "Bad Request",
                "bad_request",
                "malformed HTTP request line ending",
                false,
            ));
        }
    };

    let (method, path, query, http_minor) = match parse_request_line(req_line) {
        Ok(parsed) => parsed,
        Err(reject) => return HeadOutcome::Reject(reject),
    };

    let mut headers = Vec::new();
    let mut total_header_bytes = first_len;
    loop {
        line.clear();
        let n = match read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES, stop, deadline) {
            Ok(0) | Err(LineReadError::UnexpectedEof) => {
                return HeadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    "unexpected EOF while reading HTTP headers",
                    false,
                ));
            }
            Ok(n) => n,
            Err(LineReadError::TooLong) => {
                return HeadOutcome::Reject(RejectInfo::new(
                    431,
                    "Request Header Fields Too Large",
                    "headers_too_large",
                    format!("header line exceeded {MAX_HEADER_LINE_BYTES} bytes"),
                    true,
                ));
            }
            Err(LineReadError::TimedOut) => {
                return HeadOutcome::Reject(RejectInfo::new(
                    408,
                    "Request Timeout",
                    "request_timeout",
                    "timed out waiting for HTTP headers",
                    false,
                ));
            }
            Err(LineReadError::Shutdown) => return HeadOutcome::Shutdown,
            Err(LineReadError::Io) => return HeadOutcome::Io,
        };
        total_header_bytes = total_header_bytes.saturating_add(n);
        if total_header_bytes > MAX_TOTAL_HEADER_BYTES {
            return HeadOutcome::Reject(RejectInfo::new(
                431,
                "Request Header Fields Too Large",
                "headers_too_large",
                format!("total headers exceeded {MAX_TOTAL_HEADER_BYTES} bytes"),
                true,
            ));
        }
        let Some(trimmed) = strip_line_ending(&line) else {
            return HeadOutcome::Reject(RejectInfo::new(
                400,
                "Bad Request",
                "bad_request",
                "malformed HTTP header line ending",
                false,
            ));
        };
        if trimmed.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADER_COUNT {
            return HeadOutcome::Reject(RejectInfo::new(
                431,
                "Request Header Fields Too Large",
                "headers_too_large",
                format!("header count exceeded maximum of {MAX_HEADER_COUNT}"),
                true,
            ));
        }
        match parse_header_line(trimmed) {
            Ok((k, v)) => headers.push((k, v)),
            Err(msg) => {
                return HeadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    msg,
                    false,
                ));
            }
        }
    }

    let wants_json_from_hdrs = headers.iter().any(|(k, v)| {
        (k.eq_ignore_ascii_case("content-type") || k.eq_ignore_ascii_case("accept"))
            && contains_application_json(v)
    });

    let mut host_count = 0usize;
    let mut content_length: Option<u64> = None;
    let mut is_chunked = false;
    let mut has_transfer_encoding = false;
    let mut conn_close = false;
    let mut conn_keep_alive = false;
    let mut expect_continue = false;

    for (name, value) in &headers {
        if name.eq_ignore_ascii_case("host") {
            host_count += 1;
            if value.bytes().any(|b| b <= 0x20 || b == 0x7F) {
                return HeadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    format!("invalid Host header `{value}`"),
                    wants_json_from_hdrs,
                ));
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            // `parse_header_line` already stripped ASCII OWS (SP/HTAB); do NOT call Unicode `.trim()`.
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return HeadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    format!("invalid Content-Length `{value}`"),
                    wants_json_from_hdrs,
                ));
            }
            let Ok(parsed) = value.parse::<u64>() else {
                return HeadOutcome::Reject(RejectInfo::new(
                    413,
                    "Payload Too Large",
                    "payload_too_large",
                    "Content-Length overflows platform limit",
                    wants_json_from_hdrs,
                ));
            };
            if let Some(prev) = content_length
                && prev != parsed
            {
                return HeadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    format!("conflicting Content-Length headers ({prev} vs {parsed})"),
                    wants_json_from_hdrs,
                ));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if http_minor == 0 {
                return HeadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    "Transfer-Encoding is not permitted in HTTP/1.0 requests",
                    wants_json_from_hdrs,
                ));
            }
            if has_transfer_encoding {
                return HeadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    "duplicate Transfer-Encoding headers are not permitted",
                    wants_json_from_hdrs,
                ));
            }
            has_transfer_encoding = true;
            let raw_parts: Vec<&str> = value.split(',').map(trim_ascii_ows).collect();
            if raw_parts.is_empty() || raw_parts.iter().any(|p| p.is_empty()) {
                return HeadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    format!("malformed Transfer-Encoding header `{value}`"),
                    wants_json_from_hdrs,
                ));
            }
            if raw_parts.len() == 1 && raw_parts[0].eq_ignore_ascii_case("chunked") {
                is_chunked = true;
            } else {
                return HeadOutcome::Reject(RejectInfo::new(
                    501,
                    "Not Implemented",
                    "unsupported_transfer_encoding",
                    format!("unsupported Transfer-Encoding `{value}`"),
                    wants_json_from_hdrs,
                ));
            }
        } else if name.eq_ignore_ascii_case("connection") {
            for token in value.split(',').map(trim_ascii_ows) {
                if token.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    conn_keep_alive = true;
                }
            }
        } else if name.eq_ignore_ascii_case("expect")
            && http_minor >= 1
            && value.eq_ignore_ascii_case("100-continue")
        {
            expect_continue = true;
        }
    }

    if http_minor >= 1 {
        if host_count == 0 {
            return HeadOutcome::Reject(RejectInfo::new(
                400,
                "Bad Request",
                "bad_request",
                "missing required Host header in HTTP/1.1 request",
                wants_json_from_hdrs,
            ));
        }
        if host_count > 1 {
            return HeadOutcome::Reject(RejectInfo::new(
                400,
                "Bad Request",
                "bad_request",
                "duplicate Host headers are not permitted",
                wants_json_from_hdrs,
            ));
        }
    }

    if has_transfer_encoding && content_length.is_some() {
        return HeadOutcome::Reject(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            "request must not contain both Transfer-Encoding and Content-Length",
            wants_json_from_hdrs,
        ));
    }

    let framing = if is_chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        BodyFraming::ContentLength(len)
    } else {
        BodyFraming::None
    };

    let keep_alive = if http_minor >= 1 {
        !conn_close
    } else {
        conn_keep_alive && !conn_close
    };

    HeadOutcome::Head(ParsedHead {
        req: HttpRequest {
            method,
            path,
            query,
            headers,
            body: Vec::new(),
            keep_alive,
        },
        framing,
        expect_continue,
        wants_json_from_hdrs,
        deadline,
    })
}

fn finish_buffered_request(
    reader: &mut BufReader<TcpStream>,
    mut head: ParsedHead,
    stop: &AtomicBool,
) -> ReadOutcome {
    if let BodyFraming::ContentLength(len) = head.framing
        && len > MAX_REQUEST_BODY_BYTES as u64
    {
        return ReadOutcome::Reject(RejectInfo::new(
            413,
            "Payload Too Large",
            "payload_too_large",
            format!("request body {len} exceeds maximum {MAX_REQUEST_BODY_BYTES} bytes"),
            head.wants_json_from_hdrs,
        ));
    }

    if head.expect_continue
        && write_all_retry(reader.get_mut(), b"HTTP/1.1 100 Continue\r\n\r\n").is_err()
    {
        return ReadOutcome::Io;
    }

    head.req.body = match head.framing {
        BodyFraming::Chunked => {
            match read_chunked_body(reader, MAX_REQUEST_BODY_BYTES, stop, head.deadline) {
                Ok(b) => b,
                Err(err) => return map_body_read_error(err, head.wants_json_from_hdrs),
            }
        }
        BodyFraming::ContentLength(len) => {
            let len = usize::try_from(len).unwrap_or(MAX_REQUEST_BODY_BYTES + 1);
            let mut buf = Vec::new();
            if let Err(err) = read_exact_incremental(reader, &mut buf, len, stop, head.deadline) {
                return map_body_read_error(err, head.wants_json_from_hdrs);
            }
            buf
        }
        BodyFraming::None => Vec::new(),
    };

    ReadOutcome::Request(head.req)
}

fn map_body_read_error(err: BodyReadError, wants_json: bool) -> ReadOutcome {
    match err {
        BodyReadError::TooLarge(msg) => ReadOutcome::Reject(RejectInfo::new(
            413,
            "Payload Too Large",
            "payload_too_large",
            msg,
            wants_json,
        )),
        BodyReadError::HeadersTooLarge(msg) => ReadOutcome::Reject(RejectInfo::new(
            431,
            "Request Header Fields Too Large",
            "headers_too_large",
            msg,
            wants_json,
        )),
        BodyReadError::BadRequest(msg) => ReadOutcome::Reject(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            msg,
            wants_json,
        )),
        BodyReadError::TimedOut => ReadOutcome::Reject(RejectInfo::new(
            408,
            "Request Timeout",
            "request_timeout",
            "timed out reading HTTP request body",
            wants_json,
        )),
        BodyReadError::Shutdown => ReadOutcome::Shutdown,
        BodyReadError::Io => ReadOutcome::Io,
    }
}

fn parse_request_line(line: &[u8]) -> Result<(String, String, Option<String>, u8), RejectInfo> {
    let Ok(s) = std::str::from_utf8(line) else {
        return Err(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            "non-UTF-8 HTTP request line",
            false,
        ));
    };

    let mut parts = s.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            format!("malformed HTTP request line `{s}`"),
            false,
        ));
    };

    if method.is_empty() || !method.bytes().all(is_tchar) {
        return Err(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            format!("invalid HTTP method `{method}`"),
            false,
        ));
    }

    if !target.starts_with('/') || target.bytes().any(|b| b < 0x21 || b == 0x7F) {
        return Err(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            format!("invalid request target `{target}`"),
            false,
        ));
    }

    let minor = match version {
        "HTTP/1.1" => 1,
        "HTTP/1.0" => 0,
        other => {
            return Err(RejectInfo::new(
                505,
                "HTTP Version Not Supported",
                "http_version_not_supported",
                format!("unsupported HTTP version `{other}`"),
                false,
            ));
        }
    };

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (target.to_owned(), None),
    };

    Ok((method.to_owned(), path, query, minor))
}

fn parse_header_line(line: &[u8]) -> Result<(String, String), String> {
    let s = std::str::from_utf8(line).map_err(|_| "non-UTF-8 HTTP header line".to_owned())?;
    let (name, value) = s
        .split_once(':')
        .ok_or_else(|| format!("malformed HTTP header line `{s}`"))?;
    if name.is_empty() || !name.bytes().all(is_tchar) {
        return Err(format!("invalid HTTP header name `{name}`"));
    }
    let val = trim_ascii_ows(value);
    if val.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7F) {
        return Err(format!("invalid control character in header `{name}`"));
    }
    Ok((name.to_owned(), val.to_owned()))
}

pub(crate) fn trim_ascii_ows(s: &str) -> &str {
    s.trim_matches(|c| c == ' ' || c == '\t')
}

fn is_tchar(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

enum BodyReadError {
    TooLarge(String),
    HeadersTooLarge(String),
    BadRequest(String),
    TimedOut,
    Shutdown,
    Io,
}

fn read_exact_incremental<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    len: usize,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<(), BodyReadError> {
    out.reserve(len.min(MAX_INITIAL_BODY_ALLOC));
    let mut remaining = len;
    let mut scratch = [0u8; 8192];
    while remaining > 0 {
        if stop.load(Ordering::Acquire) {
            return Err(BodyReadError::Shutdown);
        }
        if Instant::now() >= deadline {
            return Err(BodyReadError::TimedOut);
        }
        let to_read = remaining.min(scratch.len());
        match reader.read(&mut scratch[..to_read]) {
            Ok(0) => {
                return Err(BodyReadError::BadRequest(format!(
                    "truncated HTTP request body (expected {len} bytes, {remaining} remaining)"
                )));
            }
            Ok(n) => {
                out.extend_from_slice(&scratch[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    return Err(BodyReadError::Shutdown);
                }
                if Instant::now() >= deadline {
                    return Err(BodyReadError::TimedOut);
                }
                continue;
            }
            Err(_) => return Err(BodyReadError::Io),
        }
    }
    Ok(())
}

fn read_chunked_body<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<Vec<u8>, BodyReadError> {
    let mut body = Vec::new();
    let mut line = Vec::with_capacity(64);
    loop {
        line.clear();
        let n = read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES, stop, deadline)
            .map_err(|e| match e {
                LineReadError::TooLong => {
                    BodyReadError::BadRequest("chunk size line exceeded maximum length".into())
                }
                LineReadError::UnexpectedEof => {
                    BodyReadError::BadRequest("unexpected EOF while reading chunk size".into())
                }
                LineReadError::TimedOut => BodyReadError::TimedOut,
                LineReadError::Shutdown => BodyReadError::Shutdown,
                LineReadError::Io => BodyReadError::Io,
            })?;
        if n == 0 {
            return Err(BodyReadError::BadRequest(
                "unexpected EOF while reading chunk size".into(),
            ));
        }

        // Strict RFC 9112 §7.1: chunk size line MUST end with `\r\n` and contain no embedded CR.
        let Some(raw_size_line) = strip_strict_crlf(&line) else {
            return Err(BodyReadError::BadRequest(
                "chunk size line must be terminated by CRLF without embedded CR".into(),
            ));
        };
        let size_line = std::str::from_utf8(raw_size_line)
            .map_err(|_| BodyReadError::BadRequest("non-UTF-8 chunk size line".into()))?;

        let (hex_part, ext_opt) = match size_line.split_once(';') {
            Some((h, ext)) => (h, Some(ext)),
            None => (size_line, None),
        };
        // Reject leading/trailing whitespace, tabs, Unicode whitespace, or empty size.
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BodyReadError::BadRequest(format!(
                "invalid chunk size `{hex_part}`"
            )));
        }
        if let Some(ext) = ext_opt {
            validate_chunk_extension(ext)?;
        }

        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| BodyReadError::TooLarge("chunk size overflow".into()))?;

        if chunk_len == 0 {
            let mut trailers = 0usize;
            let mut trailer_bytes = 0usize;
            loop {
                line.clear();
                let tn =
                    read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES, stop, deadline)
                        .map_err(|e| match e {
                            LineReadError::TooLong => BodyReadError::HeadersTooLarge(
                                "chunk trailer line exceeded maximum length".into(),
                            ),
                            LineReadError::UnexpectedEof => BodyReadError::BadRequest(
                                "unexpected EOF while reading chunk trailer terminator".into(),
                            ),
                            LineReadError::TimedOut => BodyReadError::TimedOut,
                            LineReadError::Shutdown => BodyReadError::Shutdown,
                            LineReadError::Io => BodyReadError::Io,
                        })?;
                if tn == 0 {
                    return Err(BodyReadError::BadRequest(
                        "unexpected EOF while reading chunk trailer terminator".into(),
                    ));
                }
                trailer_bytes = trailer_bytes.saturating_add(tn);
                if trailer_bytes > MAX_TOTAL_HEADER_BYTES {
                    return Err(BodyReadError::HeadersTooLarge(format!(
                        "chunk trailers exceeded maximum {MAX_TOTAL_HEADER_BYTES} bytes"
                    )));
                }
                let Some(trimmed) = strip_strict_crlf(&line) else {
                    return Err(BodyReadError::BadRequest(
                        "chunk trailer line must be terminated by CRLF without embedded CR".into(),
                    ));
                };
                if trimmed.is_empty() {
                    break;
                }
                trailers += 1;
                if trailers > MAX_HEADER_COUNT {
                    return Err(BodyReadError::HeadersTooLarge(format!(
                        "chunk trailer count exceeded maximum of {MAX_HEADER_COUNT}"
                    )));
                }
                parse_header_line(trimmed).map_err(BodyReadError::BadRequest)?;
            }
            break;
        }

        let new_len = body
            .len()
            .checked_add(chunk_len)
            .ok_or_else(|| BodyReadError::TooLarge("chunked body size overflow".into()))?;
        if new_len > max_bytes {
            return Err(BodyReadError::TooLarge(format!(
                "chunked request body exceeded maximum {max_bytes} bytes"
            )));
        }

        read_exact_incremental(reader, &mut body, chunk_len, stop, deadline)?;

        // Strict RFC 9112 §7.1: chunk payload MUST be followed by exact `\r\n`.
        let mut crlf = [0u8; 2];
        read_exact_byte(reader, &mut crlf[0], stop, deadline)?;
        read_exact_byte(reader, &mut crlf[1], stop, deadline)?;
        if crlf != *b"\r\n" {
            return Err(BodyReadError::BadRequest(
                "chunk payload must be terminated by CRLF".into(),
            ));
        }
    }
    Ok(body)
}

fn validate_chunk_extension(ext: &str) -> Result<(), BodyReadError> {
    for ch in ext.chars() {
        let code = ch as u32;
        if (code < 0x20 && ch != '\t') || code == 0x7F {
            return Err(BodyReadError::BadRequest(
                "invalid control character in chunk extension".into(),
            ));
        }
        if ch.is_whitespace() && !matches!(ch, ' ' | '\t') {
            return Err(BodyReadError::BadRequest(
                "invalid Unicode whitespace in chunk extension".into(),
            ));
        }
    }
    Ok(())
}

fn read_exact_byte<R: BufRead>(
    reader: &mut R,
    dst: &mut u8,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<(), BodyReadError> {
    let mut b = [0u8; 1];
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(BodyReadError::Shutdown);
        }
        if Instant::now() >= deadline {
            return Err(BodyReadError::TimedOut);
        }
        match reader.read(&mut b) {
            Ok(0) => {
                return Err(BodyReadError::BadRequest(
                    "unexpected EOF after chunk payload".into(),
                ));
            }
            Ok(_) => {
                *dst = b[0];
                return Ok(());
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    return Err(BodyReadError::Shutdown);
                }
                if Instant::now() >= deadline {
                    return Err(BodyReadError::TimedOut);
                }
                continue;
            }
            Err(_) => return Err(BodyReadError::Io),
        }
    }
}

/// Read a single `\n`-terminated line up to `max_len` bytes, checking `stop`
/// and `deadline` on every poll iteration.
///
/// Returns `Ok(0)` only on clean EOF at a line boundary (0 bytes read). If EOF
/// occurs after reading >= 1 byte without a trailing `\n`, returns
/// `Err(LineReadError::UnexpectedEof)` so truncated lines (such as `\r`+EOF)
/// are never misinterpreted as empty lines.
fn read_line_limited<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_len: usize,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<usize, LineReadError> {
    let mut total = 0usize;
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(LineReadError::Shutdown);
        }
        if Instant::now() >= deadline {
            return Err(LineReadError::TimedOut);
        }
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    return Err(LineReadError::Shutdown);
                }
                if Instant::now() >= deadline {
                    return Err(LineReadError::TimedOut);
                }
                continue;
            }
            Err(_) => return Err(LineReadError::Io),
        };
        if buf.is_empty() {
            if total == 0 {
                return Ok(0);
            }
            return Err(LineReadError::UnexpectedEof);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_len {
                return Err(LineReadError::TooLong);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let take = buf.len();
        if total + take > max_len {
            return Err(LineReadError::TooLong);
        }
        out.extend_from_slice(buf);
        reader.consume(take);
        total += take;
    }
}

/// Strip a `\r\n` (or bare `\n`) terminator from a `\n`-terminated line and
/// reject any embedded `\r` remaining in the line body.
fn strip_line_ending(line: &[u8]) -> Option<&[u8]> {
    let without_lf = line.strip_suffix(b"\n")?;
    let body = without_lf.strip_suffix(b"\r").unwrap_or(without_lf);
    if body.contains(&b'\r') {
        return None;
    }
    Some(body)
}

/// Strip a strict `\r\n` terminator and reject bare `\n` or embedded `\r`.
fn strip_strict_crlf(line: &[u8]) -> Option<&[u8]> {
    let body = line.strip_suffix(b"\r\n")?;
    if body.contains(&b'\r') {
        return None;
    }
    Some(body)
}

fn write_response<W: Write>(
    writer: &mut W,
    resp: &HttpResponse,
    keep_alive: bool,
    head_only: bool,
) -> io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut head = String::with_capacity(192);
    let _ = write!(
        head,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
        resp.status,
        resp.reason,
        resp.content_type,
        resp.body.len(),
    );
    let mut has_binary_version = false;
    for (name, value) in &resp.extra_headers {
        if name.eq_ignore_ascii_case("x-rvisor-binary-version") {
            has_binary_version = true;
        }
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if !has_binary_version {
        let _ = write!(
            head,
            "X-Rvisor-Binary-Version: {}\r\n",
            rvisor_protocol::BINARY_VERSION_TAG
        );
    }
    let _ = write!(head, "Connection: {conn}\r\n\r\n");
    write_all_retry(writer, head.as_bytes())?;
    if !head_only && !resp.body.is_empty() {
        write_all_retry(writer, &resp.body)?;
    }
    writer.flush()
}

fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write HTTP response",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
