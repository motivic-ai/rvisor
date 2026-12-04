//! Shared HTTP/1.1 client transport, active-stream cancellation, concrete
//! `SocketAddr` / bearer-token validation, and bounded RFC 8259 JSON helpers
//! backed by `rvisor_common::http1` and `rvisor_common::json`, used by internal
//! `rvisor-infra-api` clients ([`crate::api_location`] and [`crate::api_alias`]).

use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rvisor_common::http1::{self, HttpLimits, HttpRequest};

/// Maximum JSON nesting depth accepted while parsing an API response.
pub(crate) const MAX_JSON_DEPTH: usize = 64;

/// Decoded HTTP/1.1 response returned by [`ActiveStreams::get`].
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
}

/// Validate shared HTTP client configuration parameters.
pub(crate) fn validate_http_client_config(
    base_addr: SocketAddr,
    bearer_token: Option<&str>,
    connect_timeout: Duration,
    io_timeout: Duration,
    max_response_bytes: usize,
) -> Result<(), String> {
    if connect_timeout.is_zero() {
        return Err("connect_timeout must be greater than zero".into());
    }
    if io_timeout.is_zero() {
        return Err("io_timeout must be greater than zero".into());
    }
    if max_response_bytes == 0 {
        return Err("max_response_bytes must be greater than zero".into());
    }
    validate_concrete_socket_addr(base_addr, "base_addr")?;
    if let Some(tok) = bearer_token {
        validate_bearer_token(tok)?;
    }
    Ok(())
}

/// Validate a bearer token is non-empty and contains no ASCII control characters.
pub(crate) fn validate_bearer_token(tok: &str) -> Result<(), String> {
    if tok.is_empty() {
        return Err("bearer_token must not be empty".into());
    }
    if tok.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("bearer_token must not contain ASCII control characters".into());
    }
    Ok(())
}

fn is_unspecified_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_unspecified() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified())
        }
    }
}

fn is_multicast_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_multicast(),
        IpAddr::V6(v6) => {
            v6.is_multicast() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_multicast())
        }
    }
}

fn is_ipv4_limited_broadcast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_broadcast(),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some_and(|v4| v4.is_broadcast()),
    }
}

/// Reject port 0, unspecified, multicast, and broadcast socket addresses
/// (including IPv4-mapped IPv6 forms).
pub(crate) fn validate_concrete_socket_addr(addr: SocketAddr, label: &str) -> Result<(), String> {
    if addr.port() == 0 {
        return Err(format!("{label} port must not be 0"));
    }
    if is_unspecified_addr(addr.ip()) {
        return Err(format!("{label} IP must not be unspecified"));
    }
    if is_multicast_addr(addr.ip()) {
        return Err(format!("{label} IP must not be multicast"));
    }
    if is_ipv4_limited_broadcast(addr.ip()) {
        return Err(format!("{label} IP must not be broadcast"));
    }
    Ok(())
}

#[derive(Default)]
struct ClientState {
    cancelled: bool,
    next_stream_id: u64,
    active_streams: HashMap<u64, TcpStream>,
}

/// Tracks in-flight TCP streams for an HTTP client so [`Self::cancel`] can shut them down
/// promptly and prevent new requests from opening sockets.
pub(crate) struct ActiveStreams {
    label: &'static str,
    state: Mutex<ClientState>,
}

impl ActiveStreams {
    pub(crate) fn new(label: &'static str) -> Self {
        Self {
            label,
            state: Mutex::new(ClientState::default()),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }

    pub(crate) fn cancel(&self) {
        let streams: Vec<TcpStream> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cancelled = true;
            st.active_streams.drain().map(|(_, s)| s).collect()
        };
        for stream in streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn register_stream(&self, stream: &TcpStream) -> Result<ActiveStreamGuard<'_>, String> {
        let cloned = stream
            .try_clone()
            .map_err(|e| format!("clone {} socket: {e}", self.label))?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancelled {
            drop(st);
            let _ = stream.shutdown(Shutdown::Both);
            return Err(format!("{} client cancelled", self.label));
        }
        let id = st.next_stream_id;
        st.next_stream_id = st.next_stream_id.wrapping_add(1);
        st.active_streams.insert(id, cloned);
        Ok(ActiveStreamGuard {
            state: &self.state,
            id,
        })
    }

    /// Perform a single HTTP/1.1 `GET <request_target>` request against `base_addr`,
    /// enforcing `connect_timeout`, total `io_timeout`, `max_response_bytes`, and
    /// prompt cancellation via [`Self::cancel`].
    pub(crate) fn get(
        &self,
        base_addr: SocketAddr,
        bearer_token: Option<&str>,
        connect_timeout: Duration,
        io_timeout: Duration,
        max_response_bytes: usize,
        request_target: &str,
    ) -> Result<HttpResponse, String> {
        if self.is_cancelled() {
            return Err(format!("{} client cancelled", self.label));
        }

        let mut stream = TcpStream::connect_timeout(&base_addr, connect_timeout).map_err(|e| {
            if self.is_cancelled() {
                format!("{} client cancelled", self.label)
            } else {
                format!("connect {base_addr}: {e}")
            }
        })?;

        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(io_timeout))
            .map_err(|e| format!("set_read_timeout: {e}"))?;
        stream
            .set_write_timeout(Some(io_timeout))
            .map_err(|e| format!("set_write_timeout: {e}"))?;

        // Register before any I/O while checking `cancelled` under the same lock so `cancel()`
        // cannot race past registration.
        let _guard = self.register_stream(&stream)?;

        let deadline = Instant::now() + io_timeout;
        let mut req = HttpRequest::new("GET", request_target);
        req.headers.push(("Host".to_owned(), base_addr.to_string()));
        req.headers
            .push(("Accept".to_owned(), "application/json".to_owned()));
        req.headers
            .push(("Connection".to_owned(), "close".to_owned()));
        if let Some(tok) = bearer_token {
            req.headers
                .push(("Authorization".to_owned(), format!("Bearer {tok}")));
        }

        let mut writer = DeadlineStream {
            stream: &mut stream,
            deadline,
            label: self.label,
            is_cancelled: || self.is_cancelled(),
            total_read: 0,
            max_read: max_response_bytes,
        };
        http1::write_request(&mut writer, &req).map_err(|e| e.to_string())?;

        let limits = HttpLimits {
            max_start_line_bytes: max_response_bytes,
            max_headers: 128,
            max_header_bytes: max_response_bytes,
            max_body_bytes: max_response_bytes,
        };
        let mut reader = BufReader::with_capacity(
            max_response_bytes.clamp(64, 4096),
            DeadlineStream {
                stream: &mut stream,
                deadline,
                label: self.label,
                is_cancelled: || self.is_cancelled(),
                total_read: 0,
                max_read: max_response_bytes,
            },
        );
        let mut resp = http1::read_response(&mut reader, &limits).map_err(|e| match e {
            http1::HttpError::LimitExceeded(what) => {
                format!("HTTP response exceeds max_response_bytes ({what})")
            }
            other => other.to_string(),
        })?;
        if !(100..=599).contains(&resp.status) {
            return Err("HTTP status code out of range".into());
        }

        // `rvisor_common::http1::read_response` treats responses without `Content-Length` or
        // `Transfer-Encoding` as empty; for `Connection: close` responses, drain until EOF
        // within `max_response_bytes` (enforced by `DeadlineStream`).
        if resp.header("content-length").is_none() && resp.header("transfer-encoding").is_none() {
            reader
                .read_to_end(&mut resp.body)
                .map_err(|e| e.to_string())?;
        }

        Ok(HttpResponse {
            status: resp.status,
            body: resp.body,
        })
    }
}

impl Drop for ActiveStreams {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct ActiveStreamGuard<'a> {
    state: &'a Mutex<ClientState>,
    id: u64,
}

impl Drop for ActiveStreamGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_streams.remove(&self.id);
    }
}

// ===========================================================================
// Deadline + Cancellation + Wire-Budget Stream Adapter
// ===========================================================================

struct DeadlineStream<'a, F: Fn() -> bool> {
    stream: &'a mut TcpStream,
    deadline: Instant,
    label: &'static str,
    is_cancelled: F,
    total_read: usize,
    max_read: usize,
}

impl<F: Fn() -> bool> DeadlineStream<'_, F> {
    fn remaining(&self) -> io::Result<Duration> {
        if (self.is_cancelled)() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("{} client cancelled", self.label),
            ));
        }
        match self.deadline.checked_duration_since(Instant::now()) {
            Some(rem) if !rem.is_zero() => Ok(rem),
            _ => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{} fetch timed out", self.label),
            )),
        }
    }
}

impl<F: Fn() -> bool> Write for DeadlineStream<'_, F> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let rem = self.remaining()?;
            self.stream.set_write_timeout(Some(rem))?;
            match self.stream.write(buf) {
                Ok(0) => {
                    return Err(if (self.is_cancelled)() {
                        io::Error::new(
                            io::ErrorKind::Interrupted,
                            format!("{} client cancelled", self.label),
                        )
                    } else {
                        io::Error::new(
                            io::ErrorKind::WriteZero,
                            "unexpected EOF while writing HTTP request",
                        )
                    });
                }
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if is_timeout_error(&e) => {
                    return Err(if (self.is_cancelled)() {
                        io::Error::new(
                            io::ErrorKind::Interrupted,
                            format!("{} client cancelled", self.label),
                        )
                    } else {
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("{} fetch timed out", self.label),
                        )
                    });
                }
                Err(e) => {
                    return Err(if (self.is_cancelled)() {
                        io::Error::new(
                            io::ErrorKind::Interrupted,
                            format!("{} client cancelled", self.label),
                        )
                    } else {
                        e
                    });
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<F: Fn() -> bool> Read for DeadlineStream<'_, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let rem = self.remaining()?;
            self.stream.set_read_timeout(Some(rem))?;
            // Allow reading up to 1 byte past `max_read` so we can distinguish an exact-size
            // response ending in EOF from an oversized response.
            let budget = self
                .max_read
                .saturating_add(1)
                .saturating_sub(self.total_read);
            let max_len = buf.len().min(budget);
            match self.stream.read(&mut buf[..max_len]) {
                Ok(0) => {
                    if (self.is_cancelled)() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            format!("{} client cancelled", self.label),
                        ));
                    }
                    return Ok(0);
                }
                Ok(n) => {
                    self.total_read = self.total_read.saturating_add(n);
                    if self.total_read > self.max_read {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "HTTP response exceeds max_response_bytes",
                        ));
                    }
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if is_timeout_error(&e) => {
                    return Err(if (self.is_cancelled)() {
                        io::Error::new(
                            io::ErrorKind::Interrupted,
                            format!("{} client cancelled", self.label),
                        )
                    } else {
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("{} fetch timed out", self.label),
                        )
                    });
                }
                Err(e) => {
                    return Err(if (self.is_cancelled)() {
                        io::Error::new(
                            io::ErrorKind::Interrupted,
                            format!("{} client cancelled", self.label),
                        )
                    } else {
                        e
                    });
                }
            }
        }
    }
}

fn is_timeout_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

#[cfg(test)]
pub(crate) fn parse_http_status_line(line: &str) -> Result<u16, String> {
    let raw = format!("{line}\r\n\r\n");
    let mut cursor = io::Cursor::new(raw.as_bytes());
    let resp =
        http1::read_response(&mut cursor, &HttpLimits::default()).map_err(|e| e.to_string())?;
    if !(100..=599).contains(&resp.status) {
        return Err("HTTP status code out of range".into());
    }
    Ok(resp.status)
}

// ===========================================================================
// Bounded Strict RFC 8259 JSON Helpers (`rvisor_common::json`)
// ===========================================================================

pub(crate) mod json {
    use super::{HashSet, MAX_JSON_DEPTH};

    pub(crate) use rvisor_common::json::{Map as JsonObject, Value as JsonValue};

    pub(crate) fn required_str<'a>(
        obj: &'a JsonObject<String, JsonValue>,
        key: &str,
    ) -> Result<&'a str, String> {
        rvisor_common::json::req_str(obj, key).map_err(|e| e.to_string())
    }

    pub(crate) fn required_u64(
        obj: &JsonObject<String, JsonValue>,
        key: &str,
    ) -> Result<u64, String> {
        rvisor_common::json::req_u64(obj, key).map_err(|e| e.to_string())
    }

    /// Parse RFC 8259 JSON via `rvisor_common::json::parse_slice`, additionally enforcing
    /// [`MAX_JSON_DEPTH`] and rejecting duplicate keys in any JSON object.
    pub(crate) fn parse_bytes(bytes: &[u8]) -> Result<JsonValue, String> {
        let val = rvisor_common::json::parse_slice(bytes, usize::MAX).map_err(|e| e.to_string())?;
        validate_depth_and_unique_keys(bytes, MAX_JSON_DEPTH)?;
        Ok(val)
    }

    /// Single-pass validator over already-parsed valid RFC 8259 JSON bytes that enforces
    /// `max_depth` and rejects duplicate object keys.
    fn validate_depth_and_unique_keys(bytes: &[u8], max_depth: usize) -> Result<(), String> {
        enum Frame {
            Object {
                keys: HashSet<String>,
                expect_key: bool,
            },
            Array,
        }

        let mut stack: Vec<Frame> = Vec::new();
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b' ' | b'\t' | b'\r' | b'\n' => i += 1,
                b'{' => {
                    if stack.len() + 1 > max_depth {
                        return Err("JSON nesting depth exceeded".to_owned());
                    }
                    stack.push(Frame::Object {
                        keys: HashSet::new(),
                        expect_key: true,
                    });
                    i += 1;
                }
                b'[' => {
                    if stack.len() + 1 > max_depth {
                        return Err("JSON nesting depth exceeded".to_owned());
                    }
                    stack.push(Frame::Array);
                    i += 1;
                }
                b'}' | b']' => {
                    stack.pop();
                    i += 1;
                }
                b',' => {
                    if let Some(Frame::Object { expect_key, .. }) = stack.last_mut() {
                        *expect_key = true;
                    }
                    i += 1;
                }
                b':' => {
                    if let Some(Frame::Object { expect_key, .. }) = stack.last_mut() {
                        *expect_key = false;
                    }
                    i += 1;
                }
                b'"' => {
                    let start = i;
                    i += 1;
                    while i < bytes.len() {
                        match bytes[i] {
                            b'\\' => i += 2,
                            b'"' => {
                                i += 1;
                                break;
                            }
                            _ => i += 1,
                        }
                    }
                    if let Some(Frame::Object {
                        keys,
                        expect_key: true,
                    }) = stack.last_mut()
                    {
                        let decoded =
                            rvisor_common::json::parse_slice(&bytes[start..i], usize::MAX)
                                .ok()
                                .and_then(|v| match v {
                                    JsonValue::String(s) => Some(s),
                                    _ => None,
                                })
                                .unwrap_or_default();
                        if !keys.insert(decoded) {
                            return Err("duplicate key in JSON object".to_owned());
                        }
                    }
                }
                _ => i += 1,
            }
        }
        Ok(())
    }
}
