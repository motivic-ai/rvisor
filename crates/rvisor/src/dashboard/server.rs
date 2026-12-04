use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::assets::handle_static;
use super::config::{DashboardConfig, ParsedApiUrl};
use super::proxy::{handle_proxy_api, is_valid_api_path};
use super::{MAX_HEADER_COUNT, has_control_chars, trim_crlf};

const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST_HEAD_BYTES: usize = 64 * 1024;

pub(super) struct ServerState {
    pub(super) dist_dir: PathBuf,
    pub(super) upstream: ParsedApiUrl,
    pub(super) api_key: Option<String>,
    pub(super) max_upstream_bytes: usize,
    pub(super) upstream_deadline: Duration,
}

/// Running loopback dashboard HTTP/1.1 server handle.
///
/// Signals stop, wakes the listener, and joins all worker threads cleanly on
/// [`Self::shutdown`] or [`Drop`].
pub struct DashboardServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_handle: Mutex<Option<JoinHandle<()>>>,
}

impl DashboardServer {
    /// Bind the listener and spawn the accept loop thread, returning immediately.
    pub fn start(config: DashboardConfig) -> Result<Self, String> {
        let upstream = config.validate()?;
        let bind_addr = SocketAddr::new(config.bind_host, config.port);
        let listener = TcpListener::bind(bind_addr)
            .map_err(|e| format!("failed to bind dashboard listener on `{bind_addr}`: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("failed to read dashboard listener address: {e}"))?;

        let state = Arc::new(ServerState {
            dist_dir: config.dist_dir,
            upstream,
            api_key: config.api_key,
            max_upstream_bytes: config.max_upstream_bytes,
            upstream_deadline: config.upstream_deadline,
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let active_conns = Arc::new(AtomicUsize::new(0));

        let accept_handle = thread::spawn(move || {
            let mut conn_handles: Vec<JoinHandle<()>> = Vec::new();
            for incoming in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = incoming else {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                };
                if stop.load(Ordering::Acquire) {
                    break;
                }

                conn_handles.retain(|h| !h.is_finished());

                let acquired = active_conns
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                        (cur < MAX_CONCURRENT_CONNECTIONS).then_some(cur + 1)
                    })
                    .is_ok();
                if !acquired {
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let _ = send_response(
                        &stream,
                        503,
                        "application/json",
                        br#"{"error":"service_unavailable","message":"too many concurrent connections"}"#,
                        false,
                        &[],
                        true,
                    );
                    continue;
                }

                let st = Arc::clone(&state);
                let active = Arc::clone(&active_conns);
                conn_handles.push(thread::spawn(move || {
                    let _guard = ActiveConnGuard(active);
                    handle_client_connection(stream, &st);
                }));
            }
            drop(listener);
            for h in conn_handles {
                let _ = h.join();
            }
        });

        Ok(Self {
            addr,
            shutdown,
            accept_handle: Mutex::new(Some(accept_handle)),
        })
    }

    /// Return the bound socket address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Return the listening HTTP URL (`http://<host>:<port>`, with IPv6 bracketed).
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Signal the server to stop, wake the accept loop, and join all threads.
    pub fn shutdown(&self) {
        if !self.shutdown.swap(true, Ordering::SeqCst) {
            let wake_addr = connect_addr_for_bind(self.addr);
            let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(500));
        }
        let handle = self
            .accept_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

impl Drop for DashboardServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ActiveConnGuard(Arc<AtomicUsize>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Start the dashboard server in the foreground, print its listening URL to stdout,
/// optionally write `addr_file` atomically, warn on stderr if `dist_dir/index.html` is
/// missing (unless `quiet`), and wait for `SIGINT`/`SIGTERM` or stdin EOF before shutting down.
pub fn run_foreground(
    config: DashboardConfig,
    exit_on_stdin_eof: bool,
    addr_file: Option<&Path>,
    quiet: bool,
) -> Result<(), String> {
    let dist_dir = config.dist_dir.clone();
    let server = DashboardServer::start(config)?;
    let url = server.url();

    if !quiet && (!dist_dir.is_dir() || !dist_dir.join("index.html").is_file()) {
        eprintln!(
            "[dashboard] warning: {} is missing; run `npm run build` in dashboard/ to build the UI (/v1/* routes remain active).",
            dist_dir.display()
        );
    }

    if let Some(path) = addr_file {
        write_file_atomic(path, &format!("{url}\n"))?;
    }

    {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{url}").and_then(|()| stdout.flush());
    }

    let shutdown = install_termination_flag();
    let stdin_closed = Arc::new(AtomicBool::new(false));
    if exit_on_stdin_eof {
        let flag = Arc::clone(&stdin_closed);
        thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        flag.store(true, Ordering::Release);
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });
    }

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if exit_on_stdin_eof && stdin_closed.load(Ordering::Acquire) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    server.shutdown();
    Ok(())
}

fn install_termination_flag() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    {
        let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&flag));
        let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&flag));
    }
    flag
}

fn connect_addr_for_bind(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        match addr.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port()),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port()),
        }
    } else {
        addr
    }
}

fn write_file_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory `{}`: {e}", parent.display()))?;
    }
    static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("rvisor-dashboard");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let failed = |e| format!("failed to write `{}`: {e}", tmp_path.display());

    let mut open_opts = fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::OpenOptionsExt::mode(&mut open_opts, 0o600);
    }
    let mut file = open_opts.open(&tmp_path).map_err(failed)?;
    if let Err(e) = file.write_all(content.as_bytes()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(failed(e));
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to atomically move `{}`: {e}",
            path.display()
        ));
    }
    Ok(())
}

pub(super) struct ParsedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl ParsedRequest {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

enum RequestReadError {
    Eof,
    TooLarge,
    BadRequest(&'static str),
    Io,
}

fn handle_client_connection(stream: TcpStream, state: &ServerState) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));

    let req = match read_client_request(&stream) {
        Ok(r) => r,
        Err(RequestReadError::Eof | RequestReadError::Io) => return,
        Err(RequestReadError::TooLarge) => {
            let _ = send_response(
                &stream,
                431,
                "application/json",
                br#"{"error":"headers_too_large","message":"request headers exceeded 64 KiB limit"}"#,
                false,
                &[],
                true,
            );
            return;
        }
        Err(RequestReadError::BadRequest(msg)) => {
            let body = format!(r#"{{"error":"bad_request","message":"{msg}"}}"#);
            let _ = send_response(
                &stream,
                400,
                "application/json",
                body.as_bytes(),
                false,
                &[],
                true,
            );
            return;
        }
    };

    let head_only = match req.method.as_str() {
        "GET" => false,
        "HEAD" => true,
        _ => {
            let _ = send_response(
                &stream,
                405,
                "application/json",
                br#"{"error":"method_not_allowed","message":"dashboard server is read-only; use GET or HEAD"}"#,
                false,
                &[("Allow", "GET, HEAD")],
                true,
            );
            return;
        }
    };

    let target_no_frag = req
        .target
        .split_once('#')
        .map_or(req.target.as_str(), |(before, _)| before);
    let (raw_path, query) = match target_no_frag.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target_no_frag, ""),
    };

    let decoded_path = match percent_decode_once(raw_path) {
        Ok(p) => p,
        Err(()) => {
            let looks_api = raw_path == "/v1" || raw_path.starts_with("/v1/");
            send_bad_path(&stream, looks_api, head_only);
            return;
        }
    };

    let is_api = decoded_path == "/v1" || decoded_path.starts_with("/v1/");
    if has_control_chars(&decoded_path) || has_control_chars(query) {
        send_bad_path(&stream, is_api, head_only);
        return;
    }

    if is_api {
        if !is_valid_api_path(raw_path, &decoded_path) {
            let _ = send_response(
                &stream,
                400,
                "application/json",
                br#"{"error":"bad_request","message":"invalid API request path"}"#,
                head_only,
                &[],
                true,
            );
            return;
        }
        handle_proxy_api(&stream, state, &decoded_path, query, head_only);
    } else {
        handle_static(&stream, state, &decoded_path, &req, head_only);
    }
}

fn send_bad_path(stream: &TcpStream, is_api: bool, head_only: bool) {
    if is_api {
        let _ = send_response(
            stream,
            400,
            "application/json",
            br#"{"error":"bad_request","message":"invalid request path"}"#,
            head_only,
            &[],
            true,
        );
    } else {
        let _ = send_response(
            stream,
            400,
            "text/plain; charset=utf-8",
            b"bad path",
            head_only,
            &[],
            true,
        );
    }
}

fn read_client_request(stream: &TcpStream) -> Result<ParsedRequest, RequestReadError> {
    let mut reader = BufReader::with_capacity(8 * 1024, stream);
    let mut line = Vec::with_capacity(256);
    let mut total_bytes = 0usize;

    let n = read_line_bounded(&mut reader, &mut line, MAX_REQUEST_HEAD_BYTES)?;
    if n == 0 {
        return Err(RequestReadError::Eof);
    }
    total_bytes += n;

    let req_line = std::str::from_utf8(trim_crlf(&line))
        .map_err(|_| RequestReadError::BadRequest("non-UTF-8 request line"))?;
    let mut parts = req_line.split(' ');
    let method = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or(RequestReadError::BadRequest("malformed HTTP request line"))?
        .to_owned();
    let target = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or(RequestReadError::BadRequest("malformed HTTP request line"))?
        .to_owned();
    if !parts.next().is_some_and(|s| s.starts_with("HTTP/1.")) {
        return Err(RequestReadError::BadRequest("unsupported HTTP version"));
    }
    if parts.next().is_some() {
        return Err(RequestReadError::BadRequest("malformed HTTP request line"));
    }

    let mut headers = Vec::new();
    loop {
        line.clear();
        let remaining = MAX_REQUEST_HEAD_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            return Err(RequestReadError::TooLarge);
        }
        let hn = read_line_bounded(&mut reader, &mut line, remaining)?;
        if hn == 0 {
            return Err(RequestReadError::Eof);
        }
        total_bytes += hn;
        if total_bytes > MAX_REQUEST_HEAD_BYTES {
            return Err(RequestReadError::TooLarge);
        }
        let trimmed = trim_crlf(&line);
        if trimmed.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADER_COUNT {
            return Err(RequestReadError::TooLarge);
        }
        let header_str = std::str::from_utf8(trimmed)
            .map_err(|_| RequestReadError::BadRequest("non-UTF-8 request header"))?;
        let Some((name, value)) = header_str.split_once(':') else {
            return Err(RequestReadError::BadRequest("malformed HTTP header"));
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(RequestReadError::BadRequest("empty HTTP header name"));
        }
        headers.push((name.to_owned(), value.trim().to_owned()));
    }

    Ok(ParsedRequest {
        method,
        target,
        headers,
    })
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, RequestReadError> {
    let mut read_total = 0usize;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(RequestReadError::Io),
        };
        if buf.is_empty() {
            return Ok(read_total);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if read_total + take > max_bytes {
                return Err(RequestReadError::TooLarge);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            read_total += take;
            return Ok(read_total);
        }
        let take = buf.len();
        if read_total + take > max_bytes {
            return Err(RequestReadError::TooLarge);
        }
        out.extend_from_slice(buf);
        reader.consume(take);
        read_total += take;
    }
}

pub(super) fn send_response(
    mut stream: &TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    head_only: bool,
    extra_headers: &[(&str, &str)],
    no_store: bool,
) -> io::Result<()> {
    let mut header_buf = String::with_capacity(256);
    header_buf.push_str("HTTP/1.1 ");
    header_buf.push_str(&status.to_string());
    header_buf.push(' ');
    header_buf.push_str(reason_phrase(status));
    header_buf.push_str("\r\nContent-Type: ");
    header_buf.push_str(content_type);
    header_buf.push_str("\r\nContent-Length: ");
    header_buf.push_str(&body.len().to_string());
    header_buf.push_str("\r\nX-Content-Type-Options: nosniff\r\n");
    if no_store || status >= 400 {
        header_buf.push_str("Cache-Control: no-store\r\n");
    }
    for &(name, value) in extra_headers {
        header_buf.push_str(name);
        header_buf.push_str(": ");
        header_buf.push_str(value);
        header_buf.push_str("\r\n");
    }
    header_buf.push_str("Connection: close\r\n\r\n");

    stream.write_all(header_buf.as_bytes())?;
    if !head_only && !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_once(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = hex_val(bytes[i + 1]).ok_or(())?;
            let lo = hex_val(bytes[i + 2]).ok_or(())?;
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return Err(());
            }
            out.push(decoded);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return Err(());
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}
