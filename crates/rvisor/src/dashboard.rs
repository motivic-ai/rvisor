//! Native loopback dashboard static server and read-only `/v1/*` API proxy (`rvisor dashboard`).
//!
//! Zero-dependency, `#![forbid(unsafe_code)]` Rust equivalent of `dashboard/dev_server.py`'s
//! static asset server and read-only `/v1/*` reverse proxy.

use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Default maximum upstream response body size in bytes (64 MiB).
pub const DEFAULT_MAX_UPSTREAM_BYTES: usize = 64 * 1024 * 1024;
/// Default total upstream request deadline in seconds.
pub const DEFAULT_UPSTREAM_DEADLINE_SECS: u64 = 30;

const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST_HEAD_BYTES: usize = 64 * 1024;
const MAX_HEADER_COUNT: usize = 128;
const MAX_UPSTREAM_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_UPSTREAM_HEADER_BYTES: usize = 64 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_INITIAL_BODY_ALLOC: usize = 64 * 1024;

const MISSING_DIST_MESSAGE: &[u8] = b"Dashboard build directory (dashboard/dist) is missing. Run `npm run build` in dashboard/ first.\n";

const DISALLOWED_FILENAMES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "tsconfig.json",
    "vite.config.ts",
    "dev_server.py",
    "test_dev_server.py",
];

/// Parsed `http://` upstream API base URL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedApiUrl {
    pub raw: String,
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub base_path: String,
    pub direct_addr: Option<SocketAddr>,
}

/// Parse and validate an upstream `http://` API URL.
///
/// Explicitly rejects `https://` URLs with a clear diagnostic since the zero-dependency
/// HTTP/1.1 client does not speak TLS directly.
pub fn parse_api_url(input: &str) -> Result<ParsedApiUrl, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("API URL must not be empty".to_owned());
    }
    if has_control_chars(trimmed) {
        return Err("API URL contains invalid control characters".to_owned());
    }

    let rest = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        &trimmed[7..]
    } else if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        return Err(
            "https:// URLs are not supported by the zero-dependency HTTP/1.1 client; use http:// or a local TLS proxy"
                .to_owned(),
        );
    } else {
        return Err(format!(
            "unsupported API URL scheme in `{trimmed}` (expected `http://`)"
        ));
    };

    let (authority, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("missing host in API URL `{trimmed}`"));
    }
    if authority.contains('@') {
        return Err("userinfo in API URL is not supported; use RVISOR_API_KEY instead".to_owned());
    }
    if authority.contains('?') || authority.contains('#') {
        return Err(format!(
            "API base URL must not contain query or fragment: `{trimmed}`"
        ));
    }

    let (host, port, is_ipv6) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or_else(|| format!("unclosed IPv6 literal in API URL `{trimmed}`"))?;
        let host_str = &after_open[..close];
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            80
        } else if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port `{p_str}` in API URL `{trimmed}`"))?
        } else {
            return Err(format!(
                "invalid authority `{authority}` in API URL `{trimmed}`"
            ));
        };
        (host_str.to_owned(), port, true)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p_str)) if !h.contains(':') => {
                let port = p_str
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port `{p_str}` in API URL `{trimmed}`"))?;
                (h.to_owned(), port, false)
            }
            _ => (authority.to_owned(), 80, false),
        }
    };

    if host.is_empty() || host.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(format!("invalid host in API URL `{trimmed}`"));
    }
    if port == 0 {
        return Err(format!("port must be non-zero in API URL `{trimmed}`"));
    }

    let host_header = match (is_ipv6, port) {
        (true, 80) => format!("[{host}]"),
        (true, p) => format!("[{host}]:{p}"),
        (false, 80) => host.clone(),
        (false, p) => format!("{host}:{p}"),
    };

    let base_path = raw_path.trim_end_matches('/').to_owned();
    if base_path.contains('?') || base_path.contains('#') {
        return Err(format!(
            "API base URL must not contain query or fragment: `{trimmed}`"
        ));
    }

    let direct_addr = if is_ipv6 {
        format!("[{host}]:{port}").parse::<SocketAddr>().ok()
    } else {
        format!("{host}:{port}").parse::<SocketAddr>().ok()
    };

    Ok(ParsedApiUrl {
        raw: trimmed.trim_end_matches('/').to_owned(),
        host,
        port,
        host_header,
        base_path,
        direct_addr,
    })
}

/// Configuration for [`DashboardServer`].
#[derive(Clone)]
pub struct DashboardConfig {
    pub bind_host: IpAddr,
    pub port: u16,
    pub dist_dir: PathBuf,
    pub api_url: String,
    pub api_key: Option<String>,
    pub max_upstream_bytes: usize,
    pub upstream_deadline: Duration,
}

impl DashboardConfig {
    /// Create a configuration with defaults (`127.0.0.1:0`, `dashboard/dist`, 64 MiB, 30s).
    pub fn new(api_url: impl Into<String>) -> Self {
        Self {
            bind_host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            dist_dir: PathBuf::from("dashboard/dist"),
            api_url: api_url.into(),
            api_key: None,
            max_upstream_bytes: DEFAULT_MAX_UPSTREAM_BYTES,
            upstream_deadline: Duration::from_secs(DEFAULT_UPSTREAM_DEADLINE_SECS),
        }
    }

    /// Validate configuration and return the parsed upstream API URL.
    pub fn validate(&self) -> Result<ParsedApiUrl, String> {
        if self.max_upstream_bytes == 0 {
            return Err("--max-upstream-bytes must be > 0".to_owned());
        }
        if self.upstream_deadline.is_zero() {
            return Err("--upstream-deadline-secs must be > 0".to_owned());
        }
        if let Some(ref key) = self.api_key
            && has_control_chars(key)
        {
            return Err("API key contains invalid control characters".to_owned());
        }
        parse_api_url(&self.api_url)
    }
}

impl fmt::Debug for DashboardConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DashboardConfig")
            .field("bind_host", &self.bind_host)
            .field("port", &self.port)
            .field("dist_dir", &self.dist_dir)
            .field("api_url", &self.api_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("max_upstream_bytes", &self.max_upstream_bytes)
            .field("upstream_deadline", &self.upstream_deadline)
            .finish()
    }
}

struct ServerState {
    dist_dir: PathBuf,
    upstream: ParsedApiUrl,
    api_key: Option<String>,
    max_upstream_bytes: usize,
    upstream_deadline: Duration,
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

struct ParsedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl ParsedRequest {
    fn header(&self, name: &str) -> Option<&str> {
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

fn is_valid_api_path(raw_path: &str, decoded_path: &str) -> bool {
    if decoded_path.contains('\\') {
        return false;
    }
    if contains_ascii_ci(raw_path, "%2f")
        || contains_ascii_ci(decoded_path, "%2f")
        || contains_ascii_ci(raw_path, "%5c")
        || contains_ascii_ci(decoded_path, "%5c")
    {
        return false;
    }
    if decoded_path.split('/').any(|seg| seg == "." || seg == "..") {
        return false;
    }
    true
}

enum ProxyError {
    Redirect,
    TooLarge,
    Timeout,
    BadGateway,
}

fn handle_proxy_api(
    client_stream: &TcpStream,
    state: &ServerState,
    decoded_path: &str,
    query: &str,
    head_only: bool,
) {
    match execute_proxy_request(state, decoded_path, query, head_only) {
        Ok((status, content_type, body)) => {
            let _ = send_response(
                client_stream,
                status,
                &content_type,
                &body,
                head_only,
                &[],
                true,
            );
        }
        Err(ProxyError::Redirect) => {
            let _ = send_response(
                client_stream,
                502,
                "application/json",
                br#"{"error":"upstream_redirect"}"#,
                head_only,
                &[],
                true,
            );
        }
        Err(ProxyError::TooLarge) => {
            let _ = send_response(
                client_stream,
                502,
                "application/json",
                br#"{"error":"upstream_too_large"}"#,
                head_only,
                &[],
                true,
            );
        }
        Err(ProxyError::Timeout) => {
            let _ = send_response(
                client_stream,
                504,
                "application/json",
                br#"{"error":"upstream_timeout"}"#,
                head_only,
                &[],
                true,
            );
        }
        Err(ProxyError::BadGateway) => {
            let _ = send_response(
                client_stream,
                502,
                "application/json",
                br#"{"error":"bad_gateway","message":"upstream API request failed"}"#,
                head_only,
                &[],
                true,
            );
        }
    }
}

fn execute_proxy_request(
    state: &ServerState,
    decoded_path: &str,
    query: &str,
    head_only: bool,
) -> Result<(u16, String, Vec<u8>), ProxyError> {
    let deadline = Instant::now() + state.upstream_deadline;
    let safe_path = percent_encode_path(decoded_path);
    let mut target_path =
        String::with_capacity(state.upstream.base_path.len() + safe_path.len() + query.len() + 1);
    target_path.push_str(&state.upstream.base_path);
    target_path.push_str(&safe_path);
    if !query.is_empty() {
        target_path.push('?');
        target_path.push_str(query);
    }

    let mut upstream_stream = connect_upstream(&state.upstream, deadline)?;
    let _ = upstream_stream.set_nodelay(true);

    let method = if head_only { "HEAD" } else { "GET" };
    let mut req_buf = String::with_capacity(256 + target_path.len());
    req_buf.push_str(method);
    req_buf.push(' ');
    req_buf.push_str(&target_path);
    req_buf.push_str(" HTTP/1.1\r\nHost: ");
    req_buf.push_str(&state.upstream.host_header);
    req_buf.push_str("\r\nAccept: application/json\r\nConnection: close\r\n");
    if let Some(ref key) = state.api_key {
        req_buf.push_str("Authorization: Bearer ");
        req_buf.push_str(key);
        req_buf.push_str("\r\n");
    }
    req_buf.push_str("\r\n");

    let rem = remaining_timeout(deadline)?;
    upstream_stream
        .set_write_timeout(Some(rem))
        .map_err(|_| ProxyError::BadGateway)?;
    upstream_stream
        .write_all(req_buf.as_bytes())
        .map_err(map_upstream_io_err)?;
    upstream_stream.flush().map_err(map_upstream_io_err)?;

    let mut reader = BufReader::with_capacity(8 * 1024, upstream_stream);
    let (status, headers) = read_upstream_head(&mut reader, deadline)?;

    if (300..=399).contains(&status) {
        return Err(ProxyError::Redirect);
    }

    let content_type = sanitize_content_type(
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.as_str()),
    );

    let mut is_chunked = false;
    let mut has_transfer_encoding = false;
    let mut content_length: Option<usize> = None;

    for (name, value) in &headers {
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if has_transfer_encoding {
                return Err(ProxyError::BadGateway);
            }
            has_transfer_encoding = true;
            let codings: Vec<&str> = value
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if codings.len() == 1 && codings[0].eq_ignore_ascii_case("chunked") {
                is_chunked = true;
            } else {
                return Err(ProxyError::BadGateway);
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            let trimmed = value.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ProxyError::BadGateway);
            }
            let parsed = trimmed
                .parse::<usize>()
                .map_err(|_| ProxyError::BadGateway)?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(ProxyError::BadGateway);
            }
            content_length = Some(parsed);
        }
    }

    let mut body = if head_only || (100..200).contains(&status) || status == 204 || status == 304 {
        Vec::new()
    } else if is_chunked {
        read_upstream_chunked(&mut reader, state.max_upstream_bytes, deadline)?
    } else if let Some(len) = content_length {
        if len > state.max_upstream_bytes {
            return Err(ProxyError::TooLarge);
        }
        read_upstream_exact(&mut reader, len, deadline)?
    } else {
        read_upstream_to_eof(&mut reader, state.max_upstream_bytes, deadline)?
    };

    if let Some(ref key) = state.api_key
        && !key.is_empty()
        && !body.is_empty()
    {
        body = replace_bytes(&body, key.as_bytes(), b"[redacted]");
    }

    Ok((status, content_type, body))
}

fn connect_upstream(upstream: &ParsedApiUrl, deadline: Instant) -> Result<TcpStream, ProxyError> {
    if let Some(addr) = upstream.direct_addr {
        let rem = remaining_timeout(deadline)?;
        return TcpStream::connect_timeout(&addr, rem).map_err(map_upstream_io_err);
    }

    let addrs: Vec<SocketAddr> = (upstream.host.as_str(), upstream.port)
        .to_socket_addrs()
        .map_err(map_upstream_io_err)?
        .collect();
    if addrs.is_empty() {
        return Err(ProxyError::BadGateway);
    }
    let mut last_err = ProxyError::BadGateway;
    for addr in addrs {
        let rem = remaining_timeout(deadline)?;
        match TcpStream::connect_timeout(&addr, rem) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = map_upstream_io_err(e),
        }
    }
    Err(last_err)
}

fn remaining_timeout(deadline: Instant) -> Result<Duration, ProxyError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(ProxyError::Timeout);
    }
    Ok(deadline.saturating_duration_since(now))
}

fn map_upstream_io_err(err: io::Error) -> ProxyError {
    if matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) {
        ProxyError::Timeout
    } else {
        ProxyError::BadGateway
    }
}

fn read_upstream_line(
    reader: &mut BufReader<TcpStream>,
    out: &mut Vec<u8>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<usize, ProxyError> {
    out.clear();
    let mut read_total = 0usize;
    loop {
        let rem = remaining_timeout(deadline)?;
        reader
            .get_ref()
            .set_read_timeout(Some(rem))
            .map_err(|_| ProxyError::BadGateway)?;
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(map_upstream_io_err(e)),
        };
        if buf.is_empty() {
            return Ok(read_total);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if read_total + take > max_bytes {
                return Err(ProxyError::BadGateway);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            read_total += take;
            return Ok(read_total);
        }
        let take = buf.len();
        if read_total + take > max_bytes {
            return Err(ProxyError::BadGateway);
        }
        out.extend_from_slice(buf);
        reader.consume(take);
        read_total += take;
    }
}

fn read_upstream_head(
    reader: &mut BufReader<TcpStream>,
    deadline: Instant,
) -> Result<(u16, Vec<(String, String)>), ProxyError> {
    let mut line = Vec::with_capacity(256);
    let mut interim_count = 0usize;

    loop {
        let n = read_upstream_line(reader, &mut line, MAX_UPSTREAM_HEADER_LINE_BYTES, deadline)?;
        if n == 0 {
            return Err(ProxyError::BadGateway);
        }
        let status = parse_status_line(trim_crlf(&line))?;

        let mut headers = Vec::new();
        let mut total_bytes = n;
        loop {
            let hn =
                read_upstream_line(reader, &mut line, MAX_UPSTREAM_HEADER_LINE_BYTES, deadline)?;
            if hn == 0 {
                return Err(ProxyError::BadGateway);
            }
            total_bytes += hn;
            if total_bytes > MAX_UPSTREAM_HEADER_BYTES {
                return Err(ProxyError::BadGateway);
            }
            let trimmed = trim_crlf(&line);
            if trimmed.is_empty() {
                break;
            }
            if headers.len() >= MAX_HEADER_COUNT {
                return Err(ProxyError::BadGateway);
            }
            let s = std::str::from_utf8(trimmed).map_err(|_| ProxyError::BadGateway)?;
            let Some((name, value)) = s.split_once(':') else {
                return Err(ProxyError::BadGateway);
            };
            let name = name.trim();
            if name.is_empty() {
                return Err(ProxyError::BadGateway);
            }
            headers.push((name.to_owned(), value.trim().to_owned()));
        }

        if (100..200).contains(&status) && status != 101 {
            interim_count += 1;
            if interim_count > MAX_INTERIM_RESPONSES {
                return Err(ProxyError::BadGateway);
            }
            continue;
        }
        return Ok((status, headers));
    }
}

fn parse_status_line(line: &[u8]) -> Result<u16, ProxyError> {
    let s = std::str::from_utf8(line).map_err(|_| ProxyError::BadGateway)?;
    let mut parts = s.splitn(3, ' ');
    let version = parts.next().ok_or(ProxyError::BadGateway)?;
    let code_str = parts.next().ok_or(ProxyError::BadGateway)?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(ProxyError::BadGateway);
    }
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ProxyError::BadGateway);
    }
    let code = code_str
        .parse::<u16>()
        .map_err(|_| ProxyError::BadGateway)?;
    if !(100..=599).contains(&code) {
        return Err(ProxyError::BadGateway);
    }
    Ok(code)
}

fn read_upstream_exact(
    reader: &mut BufReader<TcpStream>,
    len: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ProxyError> {
    let mut out = Vec::with_capacity(len.min(MAX_INITIAL_BODY_ALLOC));
    read_upstream_exact_into(reader, &mut out, len, deadline)?;
    Ok(out)
}

fn read_upstream_exact_into(
    reader: &mut BufReader<TcpStream>,
    out: &mut Vec<u8>,
    len: usize,
    deadline: Instant,
) -> Result<(), ProxyError> {
    let mut remaining = len;
    let mut scratch = [0u8; 8192];
    while remaining > 0 {
        let rem_time = remaining_timeout(deadline)?;
        reader
            .get_ref()
            .set_read_timeout(Some(rem_time))
            .map_err(|_| ProxyError::BadGateway)?;
        let to_read = remaining.min(scratch.len());
        match reader.read(&mut scratch[..to_read]) {
            Ok(0) => return Err(ProxyError::BadGateway),
            Ok(n) => {
                out.extend_from_slice(&scratch[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(map_upstream_io_err(e)),
        }
    }
    Ok(())
}

fn read_upstream_chunked(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ProxyError> {
    let mut out = Vec::new();
    let mut line = Vec::with_capacity(128);

    loop {
        let n = read_upstream_line(reader, &mut line, MAX_UPSTREAM_HEADER_LINE_BYTES, deadline)?;
        if n == 0 {
            return Err(ProxyError::BadGateway);
        }
        let size_line =
            std::str::from_utf8(trim_crlf(&line)).map_err(|_| ProxyError::BadGateway)?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ProxyError::BadGateway);
        }
        let chunk_size = usize::from_str_radix(hex_part, 16).map_err(|_| ProxyError::BadGateway)?;

        if chunk_size == 0 {
            // Consume optional trailer lines until blank line.
            let mut trailer_bytes = 0usize;
            loop {
                let tn = read_upstream_line(
                    reader,
                    &mut line,
                    MAX_UPSTREAM_HEADER_LINE_BYTES,
                    deadline,
                )?;
                if tn == 0 {
                    return Err(ProxyError::BadGateway);
                }
                trailer_bytes += tn;
                if trailer_bytes > MAX_UPSTREAM_HEADER_BYTES {
                    return Err(ProxyError::BadGateway);
                }
                if trim_crlf(&line).is_empty() {
                    break;
                }
            }
            return Ok(out);
        }

        if out.len().saturating_add(chunk_size) > max_bytes {
            return Err(ProxyError::TooLarge);
        }
        read_upstream_exact_into(reader, &mut out, chunk_size, deadline)?;

        // Consume trailing CRLF (or LF) after chunk data.
        let tn = read_upstream_line(reader, &mut line, 4, deadline)?;
        if tn == 0 || !trim_crlf(&line).is_empty() {
            return Err(ProxyError::BadGateway);
        }
    }
}

fn read_upstream_to_eof(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ProxyError> {
    let mut out = Vec::new();
    let mut scratch = [0u8; 8192];
    loop {
        let rem_time = remaining_timeout(deadline)?;
        reader
            .get_ref()
            .set_read_timeout(Some(rem_time))
            .map_err(|_| ProxyError::BadGateway)?;
        match reader.read(&mut scratch) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(ProxyError::TooLarge);
                }
                out.extend_from_slice(&scratch[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(map_upstream_io_err(e)),
        }
    }
}

fn sanitize_content_type(raw: Option<&str>) -> String {
    match raw {
        Some(v) => {
            let trimmed = v.trim();
            if trimmed.is_empty() || has_control_chars(trimmed) {
                "application/json".to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        None => "application/json".to_owned(),
    }
}

fn handle_static(
    stream: &TcpStream,
    state: &ServerState,
    decoded_path: &str,
    req: &ParsedRequest,
    head_only: bool,
) {
    if !state.dist_dir.is_dir() {
        let _ = send_response(
            stream,
            503,
            "text/plain; charset=utf-8",
            MISSING_DIST_MESSAGE,
            head_only,
            &[],
            true,
        );
        return;
    }

    if decoded_path.contains('\\') {
        let _ = send_response(
            stream,
            400,
            "text/plain; charset=utf-8",
            b"bad path",
            head_only,
            &[],
            true,
        );
        return;
    }

    let rel = if decoded_path.is_empty() || decoded_path == "/" {
        "index.html"
    } else {
        decoded_path.trim_start_matches('/')
    };

    // Validate segments before touching the filesystem.
    let mut rel_segments: Vec<&str> = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == ".." {
            let _ = send_response(
                stream,
                403,
                "text/plain; charset=utf-8",
                b"forbidden",
                head_only,
                &[],
                true,
            );
            return;
        }
        if seg.starts_with('.') {
            let _ = send_response(
                stream,
                404,
                "text/plain; charset=utf-8",
                b"not found",
                head_only,
                &[],
                true,
            );
            return;
        }
        rel_segments.push(seg);
    }

    if let Some(&last) = rel_segments.last()
        && is_disallowed_filename(last)
    {
        let _ = send_response(
            stream,
            404,
            "text/plain; charset=utf-8",
            b"not found",
            head_only,
            &[],
            true,
        );
        return;
    }

    let Ok(canonical_dist) = fs::canonicalize(&state.dist_dir) else {
        let _ = send_response(
            stream,
            503,
            "text/plain; charset=utf-8",
            MISSING_DIST_MESSAGE,
            head_only,
            &[],
            true,
        );
        return;
    };

    let mut candidate = state.dist_dir.clone();
    for seg in &rel_segments {
        candidate.push(seg);
    }

    if fs::symlink_metadata(&candidate).is_ok() {
        let Ok(canonical_candidate) = fs::canonicalize(&candidate) else {
            let _ = send_response(
                stream,
                404,
                "text/plain; charset=utf-8",
                b"not found",
                head_only,
                &[],
                true,
            );
            return;
        };
        let Ok(rel_resolved) = canonical_candidate.strip_prefix(&canonical_dist) else {
            let _ = send_response(
                stream,
                403,
                "text/plain; charset=utf-8",
                b"forbidden",
                head_only,
                &[],
                true,
            );
            return;
        };

        for comp in rel_resolved.components() {
            if let Component::Normal(os_str) = comp
                && let Some(s) = os_str.to_str()
                && s.starts_with('.')
            {
                let _ = send_response(
                    stream,
                    404,
                    "text/plain; charset=utf-8",
                    b"not found",
                    head_only,
                    &[],
                    true,
                );
                return;
            }
        }
        if let Some(name) = rel_resolved.file_name().and_then(|s| s.to_str())
            && is_disallowed_filename(name)
        {
            let _ = send_response(
                stream,
                404,
                "text/plain; charset=utf-8",
                b"not found",
                head_only,
                &[],
                true,
            );
            return;
        }

        if canonical_candidate.is_file() {
            let Some(ctype) = static_mime_type(&canonical_candidate) else {
                let _ = send_response(
                    stream,
                    404,
                    "text/plain; charset=utf-8",
                    b"not found",
                    head_only,
                    &[],
                    true,
                );
                return;
            };
            match fs::read(&canonical_candidate) {
                Ok(data) => {
                    let _ = send_response(stream, 200, ctype, &data, head_only, &[], false);
                }
                Err(_) => {
                    let _ = send_response(
                        stream,
                        404,
                        "text/plain; charset=utf-8",
                        b"not found",
                        head_only,
                        &[],
                        true,
                    );
                }
            }
            return;
        }
    }

    let normalized_rel = rel_segments.join("/");
    if normalized_rel == "index.html" {
        let _ = send_response(
            stream,
            503,
            "text/plain; charset=utf-8",
            MISSING_DIST_MESSAGE,
            head_only,
            &[],
            true,
        );
        return;
    }

    if is_navigation_request(&normalized_rel, req) {
        let index_path = state.dist_dir.join("index.html");
        let Ok(canonical_index) = fs::canonicalize(&index_path) else {
            let _ = send_response(
                stream,
                503,
                "text/plain; charset=utf-8",
                MISSING_DIST_MESSAGE,
                head_only,
                &[],
                true,
            );
            return;
        };
        if !canonical_index.starts_with(&canonical_dist) || !canonical_index.is_file() {
            let _ = send_response(
                stream,
                503,
                "text/plain; charset=utf-8",
                MISSING_DIST_MESSAGE,
                head_only,
                &[],
                true,
            );
            return;
        }
        match fs::read(&canonical_index) {
            Ok(data) => {
                let _ = send_response(
                    stream,
                    200,
                    "text/html; charset=utf-8",
                    &data,
                    head_only,
                    &[],
                    false,
                );
            }
            Err(_) => {
                let _ = send_response(
                    stream,
                    503,
                    "text/plain; charset=utf-8",
                    MISSING_DIST_MESSAGE,
                    head_only,
                    &[],
                    true,
                );
            }
        }
        return;
    }

    let _ = send_response(
        stream,
        404,
        "text/plain; charset=utf-8",
        b"not found",
        head_only,
        &[],
        true,
    );
}

fn is_navigation_request(normalized_rel: &str, req: &ParsedRequest) -> bool {
    let normalized = normalized_rel.trim_start_matches('/');
    if normalized == "assets" || normalized.starts_with("assets/") {
        return false;
    }
    let leaf = normalized.rsplit('/').next().unwrap_or(normalized);
    if leaf.contains('.') {
        return false;
    }
    if let Some(sec_fetch_mode) = req.header("sec-fetch-mode") {
        let trimmed = sec_fetch_mode.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("navigate") {
            return false;
        }
    }
    let Some(accept) = req.header("accept") else {
        return false;
    };
    contains_ascii_ci(accept, "text/html")
}

fn is_disallowed_filename(name: &str) -> bool {
    DISALLOWED_FILENAMES
        .iter()
        .any(|&d| name.eq_ignore_ascii_case(d))
}

fn static_mime_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "html" => Some("text/html; charset=utf-8"),
        "css" => Some("text/css; charset=utf-8"),
        "js" | "mjs" => Some("application/javascript; charset=utf-8"),
        "json" => Some("application/json; charset=utf-8"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "ico" => Some("image/x-icon"),
        "woff2" => Some("font/woff2"),
        "txt" => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}

fn send_response(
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

fn trim_crlf(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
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

fn percent_encode_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b':'
                    | b'@'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b'-'
                    | b'.'
                    | b'_'
                    | b'~'
            )
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn replace_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return haystack.to_vec();
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0;
    while i < haystack.len() {
        if i + needle.len() <= haystack.len() && &haystack[i..i + needle.len()] == needle {
            out.extend_from_slice(replacement);
            i += needle.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::env;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            loop {
                let n = COUNTER.fetch_add(1, Ordering::Relaxed);
                let path = env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("failed to create test temp dir `{}`: {e}", path.display()),
                }
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct RawHttpResponse {
        status: u16,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    fn send_raw_http(addr: SocketAddr, request: &str) -> RawHttpResponse {
        let mut stream = TcpStream::connect(addr).expect("connect to dashboard server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set write timeout");
        stream
            .write_all(request.as_bytes())
            .expect("write raw HTTP request");
        stream.flush().expect("flush raw HTTP request");

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .expect("read raw HTTP response");

        let sep = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response header/body separator");
        let head = std::str::from_utf8(&raw[..sep]).expect("UTF-8 headers");
        let body = raw[sep + 4..].to_vec();

        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status code");

        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        RawHttpResponse {
            status,
            headers,
            body,
        }
    }

    struct StubUpstream {
        addr: SocketAddr,
        handle: Option<JoinHandle<()>>,
    }

    impl StubUpstream {
        fn spawn_once<F>(handler: F) -> Self
        where
            F: FnOnce(TcpStream, String) + Send + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub upstream");
            let addr = listener.local_addr().expect("stub upstream addr");
            let handle = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept upstream conn");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let req_text = String::from_utf8_lossy(&buf).into_owned();
                handler(stream, req_text);
            });
            Self {
                addr,
                handle: Some(handle),
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    impl Drop for StubUpstream {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn make_dist_dir() -> TestTempDir {
        let dir = TestTempDir::new("rvisor-dash-dist");
        fs::write(
            dir.path().join("index.html"),
            b"<!doctype html><h1>dash</h1>",
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("assets")).unwrap();
        fs::write(dir.path().join("assets/app.js"), b"console.log('rvisor');").unwrap();
        fs::write(dir.path().join("assets/style.css"), b"body{margin:0}").unwrap();
        fs::write(dir.path().join(".env"), b"SECRET=1").unwrap();
        fs::write(dir.path().join("package.json"), b"{}").unwrap();
        fs::write(dir.path().join("notes.bak"), b"nope").unwrap();
        dir
    }

    #[test]
    fn config_debug_redacts_api_key() {
        let mut cfg = DashboardConfig::new("http://127.0.0.1:8080");
        cfg.api_key = Some("super-secret-bearer-token-999".to_owned());
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-bearer-token-999"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn parse_api_url_validates_schemes_and_hosts() {
        let parsed = parse_api_url("http://127.0.0.1:8080/api/").unwrap();
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 8080);
        assert_eq!(parsed.host_header, "127.0.0.1:8080");
        assert_eq!(parsed.base_path, "/api");

        let v6 = parse_api_url("http://[::1]:9090").unwrap();
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.port, 9090);
        assert_eq!(v6.host_header, "[::1]:9090");

        let err = parse_api_url("https://api.example.com").unwrap_err();
        assert!(err.contains("https:// URLs are not supported"));
        assert!(parse_api_url("").is_err());
        assert!(parse_api_url("http://").is_err());
        assert!(parse_api_url("http://127.0.0.1:0").is_err());
        assert!(parse_api_url("ftp://127.0.0.1").is_err());
    }

    #[test]
    fn static_serving_assets_spa_fallback_and_security_filters() {
        let dist = make_dist_dir();
        let outside = TestTempDir::new("rvisor-dash-outside");
        let outside_file = outside.path().join("secret.txt");
        fs::write(&outside_file, b"top-secret").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_file, dist.path().join("escape.txt")).unwrap();
        }

        let mut cfg = DashboardConfig::new("http://127.0.0.1:1");
        cfg.dist_dir = dist.path().to_path_buf();
        let server = DashboardServer::start(cfg).unwrap();

        // Root serves index.html
        let root = send_raw_http(server.addr(), "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert_eq!(root.status, 200);
        assert_eq!(
            root.headers.get("content-type").map(String::as_str),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            root.headers
                .get("x-content-type-options")
                .map(String::as_str),
            Some("nosniff")
        );
        assert_eq!(root.body, b"<!doctype html><h1>dash</h1>");

        // JS and CSS assets
        let js = send_raw_http(
            server.addr(),
            "GET /assets/app.js HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(js.status, 200);
        assert_eq!(
            js.headers.get("content-type").map(String::as_str),
            Some("application/javascript; charset=utf-8")
        );
        assert_eq!(js.body, b"console.log('rvisor');");

        let css = send_raw_http(
            server.addr(),
            "GET /assets/style.css HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(css.status, 200);
        assert_eq!(
            css.headers.get("content-type").map(String::as_str),
            Some("text/css; charset=utf-8")
        );

        // SPA navigation fallback with Accept: text/html
        let nav = send_raw_http(
            server.addr(),
            "GET /sandboxes/job-123 HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\nSec-Fetch-Mode: navigate\r\n\r\n",
        );
        assert_eq!(nav.status, 200);
        assert_eq!(nav.body, b"<!doctype html><h1>dash</h1>");

        // Non-navigate Sec-Fetch-Mode -> 404
        let cors = send_raw_http(
            server.addr(),
            "GET /sandboxes/job-123 HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\nSec-Fetch-Mode: cors\r\n\r\n",
        );
        assert_eq!(cors.status, 404);

        // assets/foo never falls back to index.html -> 404
        let asset_miss = send_raw_http(
            server.addr(),
            "GET /assets/foo HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n",
        );
        assert_eq!(asset_miss.status, 404);

        // missing.js has dot in leaf -> 404
        let js_miss = send_raw_http(
            server.addr(),
            "GET /missing.js HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n",
        );
        assert_eq!(js_miss.status, 404);

        // Dotfile -> 404
        let dotfile = send_raw_http(
            server.addr(),
            "GET /.env HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(dotfile.status, 404);

        // Disallowed filename -> 404
        let pkg = send_raw_http(
            server.addr(),
            "GET /package.json HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(pkg.status, 404);

        // Unknown extension -> 404
        let bak = send_raw_http(
            server.addr(),
            "GET /notes.bak HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(bak.status, 404);

        // Symlink escape outside dist -> 403
        #[cfg(unix)]
        {
            let sym = send_raw_http(
                server.addr(),
                "GET /escape.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
            );
            assert_eq!(sym.status, 403);
        }
    }

    #[test]
    fn missing_dist_returns_503() {
        let base = TestTempDir::new("rvisor-dash-missing");
        let mut cfg = DashboardConfig::new("http://127.0.0.1:1");
        cfg.dist_dir = base.path().join("does-not-exist");
        let server = DashboardServer::start(cfg).unwrap();

        let resp = send_raw_http(server.addr(), "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert_eq!(resp.status, 503);
        assert_eq!(resp.body, MISSING_DIST_MESSAGE);
    }

    #[test]
    fn read_only_methods_and_path_validation() {
        let dist = make_dist_dir();
        let mut cfg = DashboardConfig::new("http://127.0.0.1:1");
        cfg.dist_dir = dist.path().to_path_buf();
        let server = DashboardServer::start(cfg).unwrap();

        for method in ["POST", "DELETE", "PUT"] {
            let resp = send_raw_http(
                server.addr(),
                &format!("{method} /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            );
            assert_eq!(resp.status, 405, "method {method}");
            assert_eq!(
                resp.headers.get("allow").map(String::as_str),
                Some("GET, HEAD")
            );
            assert_eq!(
                resp.headers.get("cache-control").map(String::as_str),
                Some("no-store")
            );
        }

        for bad_path in [
            "/v1/../secret",
            "/v1/a%2fb",
            "/v1/a%2Fb",
            "/v1/a%5cb",
            "/v1/a\\b",
            "/v1/bad%00null",
            "/v1/bad%0d%0a",
        ] {
            let resp = send_raw_http(
                server.addr(),
                &format!("GET {bad_path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            );
            assert_eq!(resp.status, 400, "bad path {bad_path}");
        }
    }

    #[test]
    fn proxy_get_and_head_forward_auth_and_redact_key() {
        let secret = "rk_live_secret_token_xyz";
        let captured = Arc::new(Mutex::new(String::new()));
        let cap_clone = Arc::clone(&captured);

        let upstream = StubUpstream::spawn_once(move |mut stream, req_text| {
            *cap_clone.lock().unwrap() = req_text;
            let body = format!(r#"{{"items":[],"echo":"{secret}"}}"#);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let mut cfg = DashboardConfig::new(upstream.url());
        cfg.api_key = Some(secret.to_owned());
        let server = DashboardServer::start(cfg).unwrap();

        let resp = send_raw_http(
            server.addr(),
            "GET /v1/frontend/sandboxes?limit=10 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(resp.status, 200);
        assert_eq!(
            resp.headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
        let body_str = String::from_utf8(resp.body).unwrap();
        assert!(!body_str.contains(secret));
        assert!(body_str.contains("[redacted]"));

        let upstream_req = captured.lock().unwrap().clone();
        assert!(upstream_req.starts_with("GET /v1/frontend/sandboxes?limit=10 HTTP/1.1\r\n"));
        assert!(upstream_req.contains(&format!("Authorization: Bearer {secret}\r\n")));

        // HEAD request
        let head_cap = Arc::new(Mutex::new(String::new()));
        let head_cap_clone = Arc::clone(&head_cap);
        let head_upstream = StubUpstream::spawn_once(move |mut stream, req_text| {
            *head_cap_clone.lock().unwrap() = req_text;
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 42\r\nConnection: close\r\n\r\n";
            stream.write_all(resp.as_bytes()).unwrap();
        });
        let mut head_cfg = DashboardConfig::new(head_upstream.url());
        head_cfg.api_key = Some(secret.to_owned());
        let head_server = DashboardServer::start(head_cfg).unwrap();

        let head_resp = send_raw_http(
            head_server.addr(),
            "HEAD /v1/frontend/sandboxes?limit=10 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(head_resp.status, 200);
        assert!(head_resp.body.is_empty());
        assert!(
            head_cap
                .lock()
                .unwrap()
                .starts_with("HEAD /v1/frontend/sandboxes?limit=10 HTTP/1.1\r\n")
        );
    }

    #[test]
    fn proxy_chunked_response_decoded_and_bounded() {
        let upstream = StubUpstream::spawn_once(|mut stream, _| {
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n7\r\n{\"ok\": \r\n5\r\ntrue}\r\n0\r\n\r\n";
            stream.write_all(resp.as_bytes()).unwrap();
        });
        let cfg = DashboardConfig::new(upstream.url());
        let server = DashboardServer::start(cfg).unwrap();

        let resp = send_raw_http(
            server.addr(),
            "GET /v1/frontend/workers HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, br#"{"ok": true}"#);

        // Oversized chunked response -> 502 upstream_too_large
        let big_upstream = StubUpstream::spawn_once(|mut stream, _| {
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n0123456789abcdef\r\n0\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        });
        let mut big_cfg = DashboardConfig::new(big_upstream.url());
        big_cfg.max_upstream_bytes = 8;
        let big_server = DashboardServer::start(big_cfg).unwrap();

        let big_resp = send_raw_http(
            big_server.addr(),
            "GET /v1/frontend/workers HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(big_resp.status, 502);
        assert_eq!(big_resp.body, br#"{"error":"upstream_too_large"}"#);
    }

    #[test]
    fn proxy_rejects_redirect_oversized_content_length_timeout_and_refused() {
        // 302 redirect -> 502 upstream_redirect
        let redir_upstream = StubUpstream::spawn_once(|mut stream, _| {
            let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(resp.as_bytes()).unwrap();
        });
        let redir_server =
            DashboardServer::start(DashboardConfig::new(redir_upstream.url())).unwrap();
        let redir_resp = send_raw_http(
            redir_server.addr(),
            "GET /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(redir_resp.status, 502);
        assert_eq!(redir_resp.body, br#"{"error":"upstream_redirect"}"#);

        // Content-Length > max_upstream_bytes -> 502 upstream_too_large
        let cl_upstream = StubUpstream::spawn_once(|mut stream, _| {
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        });
        let mut cl_cfg = DashboardConfig::new(cl_upstream.url());
        cl_cfg.max_upstream_bytes = 16;
        let cl_server = DashboardServer::start(cl_cfg).unwrap();
        let cl_resp = send_raw_http(
            cl_server.addr(),
            "GET /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(cl_resp.status, 502);
        assert_eq!(cl_resp.body, br#"{"error":"upstream_too_large"}"#);

        // Slow stall -> 504 upstream_timeout
        let stall_upstream = StubUpstream::spawn_once(|_stream, _| {
            thread::sleep(Duration::from_millis(500));
        });
        let mut stall_cfg = DashboardConfig::new(stall_upstream.url());
        stall_cfg.upstream_deadline = Duration::from_millis(120);
        let stall_server = DashboardServer::start(stall_cfg).unwrap();
        let stall_resp = send_raw_http(
            stall_server.addr(),
            "GET /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(stall_resp.status, 504);
        assert_eq!(stall_resp.body, br#"{"error":"upstream_timeout"}"#);

        // Connection refused -> 502 bad_gateway
        let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let refused_server =
            DashboardServer::start(DashboardConfig::new(format!("http://{closed_addr}"))).unwrap();
        let refused_resp = send_raw_http(
            refused_server.addr(),
            "GET /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(refused_resp.status, 502);
        assert_eq!(
            refused_resp.body,
            br#"{"error":"bad_gateway","message":"upstream API request failed"}"#
        );
    }
}
