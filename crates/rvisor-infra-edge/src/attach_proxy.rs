//! Phase 2 Step 5 (`#687`, `#689`, `#799`): Direct Interactive Attach Proxy.
//!
//! Terminates short-lived Ed25519-signed [`AttachTicket`](rvisor_infra_svid::AttachTicketClaims)
//! handshakes on a dedicated edge listener (`AttachProxy` / `rvisor-infra-edge attach-proxy`),
//! verifying tickets fail-closed via [`AttachTicketVerifier`] and routing authenticated PTY/exec
//! byte streams directly to the target sandbox's isolated control prefix
//! (`fd00:7276:0001::/48 + JobId`) — bypassing `rvisor-infra-api` completely on the byte stream.
//!
//! Preserves exact `(session_id, offset)` byte-stream resumption across both edge/client
//! reconnects and live sandbox moves (placement epoch cutovers) with zero lost and zero
//! duplicated bytes.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_svid::{
    ATTACH_TICKET_HEADER, AttachTicketClaims, AttachTicketKind, AttachTicketPublicKey,
    AttachTicketVerifier, AttachTicketVerifyOptions, MAX_ATTACH_TICKET_LEN, TicketError,
};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};

use crate::control_stream::{
    ControlAuthToken, ControlFrame, ControlStreamError, ControlStreamKind,
    DEFAULT_CONTROL_PREFIX_48, ResumableByteStream, derive_control_ipv6,
};
use crate::router::{LocationLookup, LookupResult};

/// HTTP header carrying the client's last acknowledged server byte offset (`client_ack_offset`).
pub const RESUME_OFFSET_HEADER: &str = "X-Rvisor-Resume-Offset";
/// HTTP header carrying the client's next outbound byte offset (`client_send_offset`).
pub const SEND_OFFSET_HEADER: &str = "X-Rvisor-Send-Offset";
/// Optional HTTP header asserting the expected target `JobId` (`<shard>:<seq>`).
pub const EXPECTED_JOB_ID_HEADER: &str = "X-Rvisor-Job-Id";
/// Optional HTTP header asserting the expected `session_id` (`u128`).
pub const EXPECTED_SESSION_ID_HEADER: &str = "X-Rvisor-Session-Id";
/// Optional HTTP header asserting the expected stream kind (`pty` or `exec`).
pub const EXPECTED_KIND_HEADER: &str = "X-Rvisor-Kind";

/// HTTP response header returning the authenticated session identifier.
pub const RESP_SESSION_ID_HEADER: &str = "X-Rvisor-Session-Id";
/// HTTP response header returning the sandbox's derived control-plane IPv6 address.
pub const RESP_CONTROL_IPV6_HEADER: &str = "X-Rvisor-Control-Ipv6";
/// HTTP response header returning the active placement epoch.
pub const RESP_PLACEMENT_EPOCH_HEADER: &str = "X-Rvisor-Placement-Epoch";
/// HTTP response header returning the server's highest contiguous received client byte offset.
pub const RESP_SERVER_ACK_OFFSET_HEADER: &str = "X-Rvisor-Server-Ack-Offset";
/// HTTP response header returning the server's outbound replay start offset.
pub const RESP_SERVER_SEND_OFFSET_HEADER: &str = "X-Rvisor-Server-Send-Offset";

/// 4-byte magic prefix for raw framed direct-attach handshakes.
pub const RAW_ATTACH_MAGIC: [u8; 4] = *b"RVAT";
const RAW_ATTACH_VERSION: u8 = 1;
const RAW_FLAG_JOB_ID: u8 = 1 << 0;
const RAW_FLAG_SESSION_ID: u8 = 1 << 1;
const RAW_FLAG_KIND: u8 = 1 << 2;

/// Default maximum HTTP upgrade header block size (16 KiB).
pub const DEFAULT_MAX_HANDSHAKE_HEADER_BYTES: usize = 16 * 1024;
/// Default cap on tracked session epochs for move-cutover accounting.
pub const DEFAULT_MAX_TRACKED_SESSIONS: usize = 65_536;

/// Relay poll slice used so active connections observe `shutdown()` promptly without leaking threads.
const RELAY_POLL_SLICE: Duration = Duration::from_millis(100);

/// Handshake wire mode supported by [`AttachProxy`] and [`DirectAttachClient`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AttachHandshakeMode {
    /// HTTP/1.1 `Upgrade: rvisor-attach` with `X-Rvisor-Attach-Ticket` header,
    /// followed by `ControlFrame` binary framing after `101 Switching Protocols`.
    HttpUpgrade,
    /// Compact binary `RVAT` framed handshake carrying the signed `AttachTicket` string,
    /// followed by `ControlFrame::OpenAck` and `ControlFrame` binary framing.
    RawFramed,
}

/// Configuration for [`AttachProxy`].
#[derive(Clone, Debug)]
pub struct AttachProxyConfig {
    /// Local TCP address to bind (`127.0.0.1:0` in tests).
    pub listen_addr: SocketAddr,
    /// Dedicated `/48` IPv6 prefix for warden control endpoints (`fd00:7276:0001::/48`).
    pub control_prefix_48: [u8; 6],
    /// Optional internal HMAC key used when minting the upstream `ControlAuthToken` to a warden
    /// or downstream `ControlStreamRouter`.
    pub warden_auth_key: Vec<u8>,
    /// Timeout for connecting to the target warden control endpoint.
    pub connect_timeout: Duration,
    /// Timeout for reading and validating the client's direct-attach handshake.
    pub handshake_timeout: Duration,
    /// Optional idle timeout for an established relay session.
    pub idle_timeout: Option<Duration>,
    /// Hard upper bound on HTTP upgrade request headers (prevents unbounded allocations).
    pub max_handshake_header_bytes: usize,
    /// Maximum number of recent `session_id` entries retained for move-cutover accounting.
    pub max_tracked_sessions: usize,
    /// Optional expected `target_addr` enforced against `AttachTicketClaims::target_addr`.
    pub expected_target_addr: Option<String>,
    /// Optional expected `tenant_id` enforced against `AttachTicketClaims::tenant_id`.
    pub expected_tenant_id: Option<TenantId>,
    /// Optional expected `kind` (`Pty` or `Exec`) enforced against `AttachTicketClaims::kind`.
    pub expected_kind: Option<AttachTicketKind>,
    /// When `true` (default), requires `claims.epoch == loc.epoch` (fences stale pre-move tickets).
    pub strict_epoch_match: bool,
}

impl Default for AttachProxyConfig {
    fn default() -> Self {
        Self {
            listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            control_prefix_48: DEFAULT_CONTROL_PREFIX_48,
            warden_auth_key: Vec::new(),
            connect_timeout: Duration::from_secs(5),
            handshake_timeout: Duration::from_secs(5),
            idle_timeout: None,
            max_handshake_header_bytes: DEFAULT_MAX_HANDSHAKE_HEADER_BYTES,
            max_tracked_sessions: DEFAULT_MAX_TRACKED_SESSIONS,
            expected_target_addr: None,
            expected_tenant_id: None,
            expected_kind: None,
            strict_epoch_match: true,
        }
    }
}

/// Lock-free atomic statistics exported by [`AttachProxy`].
#[derive(Debug, Default)]
pub struct AttachProxyStats {
    pub accepted: AtomicU64,
    pub rejected_invalid_ticket: AtomicU64,
    pub rejected_expired: AtomicU64,
    pub rejected_stale_epoch: AtomicU64,
    pub location_misses: AtomicU64,
    pub upstream_errors: AtomicU64,
    pub resumed_sessions: AtomicU64,
    pub bytes_client_to_warden: AtomicU64,
    pub bytes_warden_to_client: AtomicU64,
    pub move_cutovers: AtomicU64,
}

impl AttachProxyStats {
    /// Capture a point-in-time snapshot of all atomic counters.
    pub fn snapshot(&self) -> AttachProxyStatsSnapshot {
        AttachProxyStatsSnapshot {
            accepted: self.accepted.load(Ordering::Acquire),
            rejected_invalid_ticket: self.rejected_invalid_ticket.load(Ordering::Acquire),
            rejected_expired: self.rejected_expired.load(Ordering::Acquire),
            rejected_stale_epoch: self.rejected_stale_epoch.load(Ordering::Acquire),
            location_misses: self.location_misses.load(Ordering::Acquire),
            upstream_errors: self.upstream_errors.load(Ordering::Acquire),
            resumed_sessions: self.resumed_sessions.load(Ordering::Acquire),
            bytes_client_to_warden: self.bytes_client_to_warden.load(Ordering::Acquire),
            bytes_warden_to_client: self.bytes_warden_to_client.load(Ordering::Acquire),
            move_cutovers: self.move_cutovers.load(Ordering::Acquire),
        }
    }
}

/// Plain-value snapshot of [`AttachProxyStats`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AttachProxyStatsSnapshot {
    pub accepted: u64,
    pub rejected_invalid_ticket: u64,
    pub rejected_expired: u64,
    pub rejected_stale_epoch: u64,
    pub location_misses: u64,
    pub upstream_errors: u64,
    pub resumed_sessions: u64,
    pub bytes_client_to_warden: u64,
    pub bytes_warden_to_client: u64,
    pub move_cutovers: u64,
}

/// Bounded session tracker recording the most recent `(epoch, worker_addr)` observed per
/// `session_id` so reconnects and live sandbox move cutovers are accounted accurately.
struct SessionEpochTracker {
    cap: usize,
    entries: HashMap<u128, (PlacementEpoch, SocketAddr)>,
    order: VecDeque<u128>,
}

impl SessionEpochTracker {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Record `(epoch, worker_addr)` for `session_id`, returning `(was_seen, is_move_cutover)`.
    fn record(
        &mut self,
        session_id: u128,
        epoch: PlacementEpoch,
        worker_addr: SocketAddr,
    ) -> (bool, bool) {
        if let Some((prev_epoch, prev_addr)) = self.entries.get_mut(&session_id) {
            let cutover = epoch.0 > prev_epoch.0 || worker_addr != *prev_addr;
            *prev_epoch = epoch;
            *prev_addr = worker_addr;
            return (true, cutover);
        }
        if self.entries.len() >= self.cap
            && let Some(evicted) = self.order.pop_front()
        {
            self.entries.remove(&evicted);
        }
        self.entries.insert(session_id, (epoch, worker_addr));
        self.order.push_back(session_id);
        (false, false)
    }
}

/// Dedicated direct interactive attach proxy verifying `rvisor-infra-svid` signed tickets
/// and relaying resumable PTY/exec byte streams directly to the sandbox's isolated control
/// endpoint (`fd00:7276:0001::/48 + JobId`).
pub struct AttachProxy {
    listen_addr: SocketAddr,
    verifier: Arc<AttachTicketVerifier>,
    stats: Arc<AttachProxyStats>,
    stop: Arc<AtomicBool>,
    session_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl AttachProxy {
    /// Bind `config.listen_addr` (`127.0.0.1:0` in tests) and spawn the direct-attach proxy.
    pub fn start(
        config: AttachProxyConfig,
        verifier: Arc<AttachTicketVerifier>,
        location_lookup: Arc<dyn LocationLookup>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen_addr)?;
        let listen_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stats = Arc::new(AttachProxyStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(SessionEpochTracker::new(
            config.max_tracked_sessions,
        )));
        let session_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let verifier_bg = Arc::clone(&verifier);
        let stats_bg = Arc::clone(&stats);
        let stop_bg = Arc::clone(&stop);
        let threads_bg = Arc::clone(&session_threads);

        let accept_thread = thread::Builder::new()
            .name("rvisor-attach-proxy".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let cfg = config.clone();
                            let ver = Arc::clone(&verifier_bg);
                            let loc = Arc::clone(&location_lookup);
                            let st = Arc::clone(&stats_bg);
                            let tr = Arc::clone(&tracker);
                            let stop_flag = Arc::clone(&stop_bg);
                            if let Ok(handle) = thread::Builder::new()
                                .name("rvisor-attach-session".into())
                                .spawn(move || {
                                    handle_attach_session(stream, cfg, ver, loc, st, tr, stop_flag);
                                })
                            {
                                let mut list = threads_bg.lock().unwrap();
                                // Reap completed session threads so the vector stays bounded.
                                list.retain(|h| !h.is_finished());
                                list.push(handle);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
            })?;

        Ok(Self {
            listen_addr,
            verifier,
            stats,
            stop,
            session_threads,
            accept_thread: Some(accept_thread),
        })
    }

    /// Returns the bound local TCP address.
    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Returns a shared reference to the underlying [`AttachTicketVerifier`].
    pub fn verifier(&self) -> &Arc<AttachTicketVerifier> {
        &self.verifier
    }

    /// Live-rotates in a new verifying public key (`kid`) without restarting the proxy.
    pub fn add_ticket_key(&self, key: AttachTicketPublicKey) {
        self.verifier.add_key(key);
    }

    /// Retires a verifying public key (`kid`) after its grace window expires.
    pub fn remove_ticket_key(&self, kid: u32) -> bool {
        self.verifier.remove_key(kid)
    }

    /// Atomically replaces the active/grace verifying key set.
    pub fn replace_ticket_keys(&self, keys: impl IntoIterator<Item = AttachTicketPublicKey>) {
        self.verifier.replace_keys(keys);
    }

    /// Returns a point-in-time snapshot of the proxy's lock-free atomic statistics.
    pub fn stats(&self) -> AttachProxyStatsSnapshot {
        self.stats.snapshot()
    }

    /// Gracefully stops the accept loop and joins all active session threads.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut list = self.session_threads.lock().unwrap();
            std::mem::take(&mut *list)
        };
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for AttachProxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ===========================================================================
// Handshake Parsing & Error Responses
// ===========================================================================

#[derive(Debug)]
struct ParsedHandshake {
    mode: AttachHandshakeMode,
    ticket: String,
    client_ack_offset: u64,
    client_send_offset: u64,
    expected_job_id: Option<JobId>,
    expected_session_id: Option<u128>,
    expected_kind: Option<AttachTicketKind>,
    leftover: Vec<u8>,
}

enum HandshakeReadError {
    TooLarge(AttachHandshakeMode, &'static str),
    Malformed(AttachHandshakeMode, String),
    Io,
}

fn read_chunk_with_deadline(
    stream: &mut TcpStream,
    buf: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<usize, HandshakeReadError> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(HandshakeReadError::Io);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(HandshakeReadError::Io);
        }
        let remaining = deadline.saturating_duration_since(now);
        let slice = remaining.min(RELAY_POLL_SLICE);
        if slice.is_zero() {
            return Err(HandshakeReadError::Io);
        }
        let _ = stream.set_read_timeout(Some(slice));
        match stream.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => return Err(HandshakeReadError::Io),
        }
    }
}

fn read_exact_with_deadline(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<(), HandshakeReadError> {
    while !buf.is_empty() {
        let n = read_chunk_with_deadline(stream, buf, deadline, stop)?;
        if n == 0 {
            return Err(HandshakeReadError::Io);
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

fn read_handshake(
    stream: &mut TcpStream,
    max_header_bytes: usize,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<ParsedHandshake, HandshakeReadError> {
    let mut prefix = [0u8; 4];
    read_exact_with_deadline(stream, &mut prefix, deadline, stop)?;

    if prefix == RAW_ATTACH_MAGIC {
        read_raw_handshake(stream, deadline, stop)
    } else if &prefix == b"GET " || &prefix == b"POST" {
        read_http_handshake(stream, &prefix, max_header_bytes, deadline, stop)
    } else {
        Err(HandshakeReadError::Malformed(
            AttachHandshakeMode::RawFramed,
            "unrecognized attach handshake prefix".into(),
        ))
    }
}

fn read_raw_handshake(
    stream: &mut TcpStream,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<ParsedHandshake, HandshakeReadError> {
    let mut fixed = [0u8; 1 + 1 + 8 + 8 + 2];
    read_exact_with_deadline(stream, &mut fixed, deadline, stop)?;
    let version = fixed[0];
    if version != RAW_ATTACH_VERSION {
        return Err(HandshakeReadError::Malformed(
            AttachHandshakeMode::RawFramed,
            format!("unsupported raw attach version {version}"),
        ));
    }
    let flags = fixed[1];
    let client_ack_offset = u64::from_le_bytes(fixed[2..10].try_into().unwrap());
    let client_send_offset = u64::from_le_bytes(fixed[10..18].try_into().unwrap());
    let ticket_len = u16::from_le_bytes(fixed[18..20].try_into().unwrap()) as usize;

    if ticket_len == 0 {
        return Err(HandshakeReadError::Malformed(
            AttachHandshakeMode::RawFramed,
            "missing attach ticket".into(),
        ));
    }
    if ticket_len > MAX_ATTACH_TICKET_LEN {
        return Err(HandshakeReadError::TooLarge(
            AttachHandshakeMode::RawFramed,
            "attach ticket exceeds maximum length",
        ));
    }

    let mut ticket_buf = vec![0u8; ticket_len];
    read_exact_with_deadline(stream, &mut ticket_buf, deadline, stop)?;
    let ticket = String::from_utf8(ticket_buf).map_err(|_| {
        HandshakeReadError::Malformed(
            AttachHandshakeMode::RawFramed,
            "attach ticket is not valid UTF-8".into(),
        )
    })?;

    let expected_job_id = if flags & RAW_FLAG_JOB_ID != 0 {
        let mut jb = [0u8; JobId::WIRE_LEN];
        read_exact_with_deadline(stream, &mut jb, deadline, stop)?;
        Some(JobId::from_le_bytes(jb))
    } else {
        None
    };

    let expected_session_id = if flags & RAW_FLAG_SESSION_ID != 0 {
        let mut sb = [0u8; 16];
        read_exact_with_deadline(stream, &mut sb, deadline, stop)?;
        Some(u128::from_le_bytes(sb))
    } else {
        None
    };

    let expected_kind = if flags & RAW_FLAG_KIND != 0 {
        let mut kb = [0u8; 1];
        read_exact_with_deadline(stream, &mut kb, deadline, stop)?;
        match kb[0] {
            1 => Some(AttachTicketKind::Pty),
            2 => Some(AttachTicketKind::Exec),
            other => {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::RawFramed,
                    format!("unknown attach kind {other}"),
                ));
            }
        }
    } else {
        None
    };

    Ok(ParsedHandshake {
        mode: AttachHandshakeMode::RawFramed,
        ticket,
        client_ack_offset,
        client_send_offset,
        expected_job_id,
        expected_session_id,
        expected_kind,
        leftover: Vec::new(),
    })
}

fn read_http_handshake(
    stream: &mut TcpStream,
    prefix: &[u8; 4],
    max_header_bytes: usize,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<ParsedHandshake, HandshakeReadError> {
    let limit = max_header_bytes.max(1024);
    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(prefix);

    let mut header_end = None;
    let mut tmp = [0u8; 1024];
    while header_end.is_none() {
        let n = read_chunk_with_deadline(stream, &mut tmp, deadline, stop)?;
        if n == 0 {
            return Err(HandshakeReadError::Malformed(
                AttachHandshakeMode::HttpUpgrade,
                "unexpected EOF before end of HTTP headers".into(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_http_header_end(&buf) {
            if pos > limit {
                return Err(HandshakeReadError::TooLarge(
                    AttachHandshakeMode::HttpUpgrade,
                    "HTTP attach headers exceed maximum length",
                ));
            }
            header_end = Some(pos);
        } else if buf.len() > limit {
            return Err(HandshakeReadError::TooLarge(
                AttachHandshakeMode::HttpUpgrade,
                "HTTP attach headers exceed maximum length",
            ));
        }
    }

    let end = header_end.expect("loop terminated with Some");
    let head_bytes = &buf[..end - 4];
    let leftover = buf[end..].to_vec();

    let head = std::str::from_utf8(head_bytes).map_err(|_| {
        HandshakeReadError::Malformed(
            AttachHandshakeMode::HttpUpgrade,
            "HTTP headers are not valid UTF-8".into(),
        )
    })?;

    let mut lines = head.split("\r\n");
    let req_line = lines.next().ok_or_else(|| {
        HandshakeReadError::Malformed(
            AttachHandshakeMode::HttpUpgrade,
            "missing HTTP request line".into(),
        )
    })?;
    if req_line.contains('\r') || req_line.contains('\n') {
        return Err(HandshakeReadError::Malformed(
            AttachHandshakeMode::HttpUpgrade,
            "bare CR or LF in HTTP request line".into(),
        ));
    }

    let mut ticket: Option<String> = None;
    let mut client_ack_offset: Option<u64> = None;
    let mut client_send_offset: Option<u64> = None;
    let mut expected_job_id: Option<JobId> = None;
    let mut expected_session_id: Option<u128> = None;
    let mut expected_kind: Option<AttachTicketKind> = None;

    for line in lines {
        if line.contains('\r') || line.contains('\n') {
            return Err(HandshakeReadError::Malformed(
                AttachHandshakeMode::HttpUpgrade,
                "bare CR or LF in HTTP header line".into(),
            ));
        }
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(HandshakeReadError::Malformed(
                AttachHandshakeMode::HttpUpgrade,
                "malformed HTTP header line".into(),
            ));
        };
        let name = name.trim();
        let val = val.trim();

        if name.eq_ignore_ascii_case(ATTACH_TICKET_HEADER) {
            if ticket.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {ATTACH_TICKET_HEADER} header"),
                ));
            }
            if val.len() > MAX_ATTACH_TICKET_LEN {
                return Err(HandshakeReadError::TooLarge(
                    AttachHandshakeMode::HttpUpgrade,
                    "attach ticket exceeds maximum length",
                ));
            }
            ticket = Some(val.to_owned());
        } else if name.eq_ignore_ascii_case(RESUME_OFFSET_HEADER) {
            if client_ack_offset.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {RESUME_OFFSET_HEADER} header"),
                ));
            }
            client_ack_offset = Some(val.parse::<u64>().map_err(|_| {
                HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("invalid {RESUME_OFFSET_HEADER}"),
                )
            })?);
        } else if name.eq_ignore_ascii_case(SEND_OFFSET_HEADER) {
            if client_send_offset.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {SEND_OFFSET_HEADER} header"),
                ));
            }
            client_send_offset = Some(val.parse::<u64>().map_err(|_| {
                HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("invalid {SEND_OFFSET_HEADER}"),
                )
            })?);
        } else if name.eq_ignore_ascii_case(EXPECTED_JOB_ID_HEADER) {
            if expected_job_id.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {EXPECTED_JOB_ID_HEADER} header"),
                ));
            }
            expected_job_id = Some(parse_job_id_str(val).map_err(|msg| {
                HandshakeReadError::Malformed(AttachHandshakeMode::HttpUpgrade, msg)
            })?);
        } else if name.eq_ignore_ascii_case(EXPECTED_SESSION_ID_HEADER) {
            if expected_session_id.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {EXPECTED_SESSION_ID_HEADER} header"),
                ));
            }
            let sid = parse_u128_str(val).map_err(|msg| {
                HandshakeReadError::Malformed(AttachHandshakeMode::HttpUpgrade, msg)
            })?;
            expected_session_id = Some(sid);
        } else if name.eq_ignore_ascii_case(EXPECTED_KIND_HEADER) {
            if expected_kind.is_some() {
                return Err(HandshakeReadError::Malformed(
                    AttachHandshakeMode::HttpUpgrade,
                    format!("duplicate {EXPECTED_KIND_HEADER} header"),
                ));
            }
            let kind = match val.to_ascii_lowercase().as_str() {
                "pty" => AttachTicketKind::Pty,
                "exec" => AttachTicketKind::Exec,
                _ => {
                    return Err(HandshakeReadError::Malformed(
                        AttachHandshakeMode::HttpUpgrade,
                        format!("invalid {EXPECTED_KIND_HEADER}"),
                    ));
                }
            };
            expected_kind = Some(kind);
        }
    }

    let ticket = ticket.ok_or_else(|| {
        HandshakeReadError::Malformed(
            AttachHandshakeMode::HttpUpgrade,
            format!("missing {ATTACH_TICKET_HEADER} header"),
        )
    })?;

    Ok(ParsedHandshake {
        mode: AttachHandshakeMode::HttpUpgrade,
        ticket,
        client_ack_offset: client_ack_offset.unwrap_or(0),
        client_send_offset: client_send_offset.unwrap_or(0),
        expected_job_id,
        expected_session_id,
        expected_kind,
        leftover,
    })
}

fn find_http_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|idx| idx + 4)
}

/// Parse `<shard>:<seq>` into a [`JobId`].
pub fn parse_job_id_str(s: &str) -> Result<JobId, String> {
    let (shard_s, seq_s) = s
        .split_once(':')
        .ok_or_else(|| format!("invalid job_id `{s}` (expected <shard>:<seq>)"))?;
    let shard: u16 = shard_s
        .trim()
        .parse()
        .map_err(|e| format!("invalid job_id shard `{shard_s}`: {e}"))?;
    let sequence: u64 = seq_s
        .trim()
        .parse()
        .map_err(|e| format!("invalid job_id sequence `{seq_s}`: {e}"))?;
    Ok(JobId::new(shard, sequence))
}

fn parse_u128_str(s: &str) -> Result<u128, String> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u128::from_str_radix(hex, 16).map_err(|e| format!("invalid hex session_id `{s}`: {e}"))
    } else {
        s.parse::<u128>()
            .map_err(|e| format!("invalid session_id `{s}`: {e}"))
    }
}

fn write_error_response(
    stream: &mut TcpStream,
    mode: AttachHandshakeMode,
    code: u16,
    message: &str,
) {
    match mode {
        AttachHandshakeMode::HttpUpgrade => {
            let reason = http_reason_phrase(code);
            let resp = format!(
                "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
                message.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
        AttachHandshakeMode::RawFramed => {
            let _ = ControlFrame::Error {
                code,
                message: message.to_owned(),
            }
            .write_to(stream);
        }
    }
}

fn http_reason_phrase(code: u16) -> &'static str {
    match code {
        101 => "Switching Protocols",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn map_ticket_kind(kind: AttachTicketKind) -> ControlStreamKind {
    match kind {
        AttachTicketKind::Pty => ControlStreamKind::Pty,
        AttachTicketKind::Exec => ControlStreamKind::Exec,
    }
}

// ===========================================================================
// Per-Connection Attach Session Handler
// ===========================================================================

fn handle_attach_session(
    mut client: TcpStream,
    config: AttachProxyConfig,
    verifier: Arc<AttachTicketVerifier>,
    location_lookup: Arc<dyn LocationLookup>,
    stats: Arc<AttachProxyStats>,
    tracker: Arc<Mutex<SessionEpochTracker>>,
    stop: Arc<AtomicBool>,
) {
    let handshake_deadline = Instant::now() + config.handshake_timeout;
    let _ = client.set_nodelay(true);
    let _ = client.set_write_timeout(Some(config.handshake_timeout));

    // 1. Parse bounded direct-attach handshake (HTTP Upgrade or Raw RVAT) under a single total deadline.
    let hs = match read_handshake(
        &mut client,
        config.max_handshake_header_bytes,
        handshake_deadline,
        &stop,
    ) {
        Ok(hs) => hs,
        Err(HandshakeReadError::TooLarge(mode, msg)) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(&mut client, mode, 413, msg);
            return;
        }
        Err(HandshakeReadError::Malformed(mode, msg)) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(&mut client, mode, 400, &msg);
            return;
        }
        Err(HandshakeReadError::Io) => return,
    };
    if stop.load(Ordering::Acquire) {
        return;
    }

    // 2. Cryptographically verify the signed AttachTicket fail-closed before any upstream I/O.
    let mut verify_opts = AttachTicketVerifyOptions::at(current_unix_ms());
    if let Some(job_id) = hs.expected_job_id {
        verify_opts = verify_opts.with_job_id(job_id);
    }
    if let Some(kind) = config.expected_kind.or(hs.expected_kind) {
        verify_opts = verify_opts.with_kind(kind);
    }
    if let Some(ref target_addr) = config.expected_target_addr {
        verify_opts = verify_opts.with_target_addr(target_addr.clone());
    }

    let claims: AttachTicketClaims = match verifier.verify(&hs.ticket, &verify_opts) {
        Ok(c) => c,
        Err(TicketError::Expired) => {
            stats.rejected_expired.fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, 401, "attach ticket expired");
            return;
        }
        Err(TicketError::TooLarge) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(
                &mut client,
                hs.mode,
                413,
                "attach ticket exceeds maximum length",
            );
            return;
        }
        Err(TicketError::ClaimMismatch(msg)) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, 403, &msg);
            return;
        }
        Err(err) => {
            stats
                .rejected_invalid_ticket
                .fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, 401, &err.to_string());
            return;
        }
    };

    // Enforce optional tenant_id / session_id / kind assertions.
    if let Some(expected_tenant) = config.expected_tenant_id
        && claims.tenant_id != expected_tenant
    {
        stats
            .rejected_invalid_ticket
            .fetch_add(1, Ordering::Release);
        write_error_response(&mut client, hs.mode, 403, "attach ticket tenant mismatch");
        return;
    }
    if let Some(expected_sid) = hs.expected_session_id
        && claims.session_id != expected_sid
    {
        stats
            .rejected_invalid_ticket
            .fetch_add(1, Ordering::Release);
        write_error_response(
            &mut client,
            hs.mode,
            403,
            "attach ticket session_id mismatch",
        );
        return;
    }
    if let Some(client_kind) = hs.expected_kind
        && claims.kind != client_kind
    {
        stats
            .rejected_invalid_ticket
            .fetch_add(1, Ordering::Release);
        write_error_response(&mut client, hs.mode, 403, "attach ticket kind mismatch");
        return;
    }

    // 3. Resolve sandbox's active placement and enforce placement-epoch fencing.
    let loc = match location_lookup.lookup_location(claims.job_id) {
        LookupResult::Found(l) => l,
        LookupResult::NotFound | LookupResult::Pending => {
            stats.location_misses.fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, 404, "sandbox location unavailable");
            return;
        }
    };

    if (config.strict_epoch_match && claims.epoch != loc.epoch) || claims.epoch.0 < loc.epoch.0 {
        stats.rejected_stale_epoch.fetch_add(1, Ordering::Release);
        stats
            .rejected_invalid_ticket
            .fetch_add(1, Ordering::Release);
        write_error_response(
            &mut client,
            hs.mode,
            409,
            &format!(
                "stale placement epoch: ticket epoch {} != active epoch {}",
                claims.epoch.0, loc.epoch.0
            ),
        );
        return;
    }

    let control_ipv6 = derive_control_ipv6(config.control_prefix_48, claims.job_id);

    // 4. Connect directly to the target worker's warden control endpoint (bypassing rvisor-infra-api).
    let mut upstream = match TcpStream::connect_timeout(&loc.worker_addr, config.connect_timeout) {
        Ok(s) => s,
        Err(_) => {
            stats.upstream_errors.fetch_add(1, Ordering::Release);
            write_error_response(
                &mut client,
                hs.mode,
                502,
                "failed to reach warden control endpoint",
            );
            return;
        }
    };
    let _ = upstream.set_nodelay(true);
    let _ = upstream.set_read_timeout(Some(config.handshake_timeout));
    let _ = upstream.set_write_timeout(Some(config.handshake_timeout));

    // Mint internal ControlAuthToken from verified AttachTicketClaims and open resumable stream.
    let internal_token = ControlAuthToken::sign(
        &config.warden_auth_key,
        claims.session_id,
        claims.job_id,
        claims.tenant_id,
        claims.exp_unix_ms,
        map_ticket_kind(claims.kind),
    );
    let forward_open = ControlFrame::Open {
        token: internal_token,
        client_ack_offset: hs.client_ack_offset,
        client_send_offset: hs.client_send_offset,
    };
    if forward_open.write_to(&mut upstream).is_err() {
        stats.upstream_errors.fetch_add(1, Ordering::Release);
        write_error_response(
            &mut client,
            hs.mode,
            502,
            "failed to send Open to warden control endpoint",
        );
        return;
    }

    let (server_ack_offset, server_send_offset) = match ControlFrame::read_from(&mut upstream) {
        Ok(ControlFrame::OpenAck {
            server_ack_offset,
            server_send_offset,
            ..
        }) => (server_ack_offset, server_send_offset),
        Ok(ControlFrame::Error { code, message }) => {
            stats.upstream_errors.fetch_add(1, Ordering::Release);
            write_error_response(&mut client, hs.mode, code, &message);
            return;
        }
        Ok(_) | Err(_) => {
            stats.upstream_errors.fetch_add(1, Ordering::Release);
            write_error_response(
                &mut client,
                hs.mode,
                502,
                "invalid OpenAck from warden control endpoint",
            );
            return;
        }
    };

    // 5. Send handshake acceptance response to client.
    match hs.mode {
        AttachHandshakeMode::HttpUpgrade => {
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: rvisor-attach\r\n\
                 Connection: Upgrade\r\n\
                 {RESP_SESSION_ID_HEADER}: {}\r\n\
                 {RESP_CONTROL_IPV6_HEADER}: {control_ipv6}\r\n\
                 {RESP_PLACEMENT_EPOCH_HEADER}: {}\r\n\
                 {RESP_SERVER_ACK_OFFSET_HEADER}: {server_ack_offset}\r\n\
                 {RESP_SERVER_SEND_OFFSET_HEADER}: {server_send_offset}\r\n\r\n",
                claims.session_id, loc.epoch.0
            );
            if client.write_all(resp.as_bytes()).is_err() || client.flush().is_err() {
                return;
            }
        }
        AttachHandshakeMode::RawFramed => {
            let ack = ControlFrame::OpenAck {
                session_id: claims.session_id,
                server_ack_offset,
                server_send_offset,
                control_ipv6,
                epoch: loc.epoch,
            };
            if ack.write_to(&mut client).is_err() {
                return;
            }
        }
    }

    // 6. Account accepted session, resumption, and live move cutover metrics.
    stats.accepted.fetch_add(1, Ordering::Release);
    let (was_seen, is_move_cutover) = {
        let mut tr = tracker.lock().unwrap();
        tr.record(claims.session_id, loc.epoch, loc.worker_addr)
    };
    if was_seen || hs.client_ack_offset > 0 || hs.client_send_offset > 0 {
        stats.resumed_sessions.fetch_add(1, Ordering::Release);
    }
    if is_move_cutover {
        stats.move_cutovers.fetch_add(1, Ordering::Release);
    }

    // Forward any pipelined client bytes that arrived right after HTTP `\r\n\r\n`.
    if !hs.leftover.is_empty() {
        if upstream.write_all(&hs.leftover).is_err() {
            return;
        }
        stats
            .bytes_client_to_warden
            .fetch_add(hs.leftover.len() as u64, Ordering::Release);
    }

    // 7. Bidirectional byte-stream relay with bounded buffers and graceful shutdown checks.
    let _ = client.set_read_timeout(Some(RELAY_POLL_SLICE));
    let _ = client.set_write_timeout(Some(config.connect_timeout));
    let _ = upstream.set_read_timeout(Some(RELAY_POLL_SLICE));
    let _ = upstream.set_write_timeout(Some(config.connect_timeout));

    let Ok(mut client_r) = client.try_clone() else {
        return;
    };
    let Ok(mut upstream_w) = upstream.try_clone() else {
        return;
    };

    let stats_c2u = Arc::clone(&stats);
    let stop_c2u = Arc::clone(&stop);
    let session_stop = Arc::new(AtomicBool::new(false));
    let session_stop_c2u = Arc::clone(&session_stop);
    let idle_timeout = config.idle_timeout;

    let c2u = thread::spawn(move || {
        let mut buf = [0u8; 16_384];
        let mut last_io = Instant::now();
        loop {
            if stop_c2u.load(Ordering::Acquire) || session_stop_c2u.load(Ordering::Acquire) {
                let _ = upstream_w.shutdown(Shutdown::Both);
                break;
            }
            match client_r.read(&mut buf) {
                Ok(0) => {
                    let _ = upstream_w.shutdown(Shutdown::Write);
                    break;
                }
                Ok(n) => {
                    last_io = Instant::now();
                    if upstream_w.write_all(&buf[..n]).is_err() {
                        let _ = client_r.shutdown(Shutdown::Both);
                        break;
                    }
                    stats_c2u
                        .bytes_client_to_warden
                        .fetch_add(n as u64, Ordering::Release);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    if let Some(limit) = idle_timeout
                        && last_io.elapsed() >= limit
                    {
                        let _ = upstream_w.shutdown(Shutdown::Both);
                        let _ = client_r.shutdown(Shutdown::Both);
                        break;
                    }
                    continue;
                }
                Err(_) => {
                    let _ = upstream_w.shutdown(Shutdown::Both);
                    break;
                }
            }
        }
    });

    let mut buf = [0u8; 16_384];
    let mut last_io = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) {
            session_stop.store(true, Ordering::Release);
            let _ = client.shutdown(Shutdown::Both);
            let _ = upstream.shutdown(Shutdown::Both);
            break;
        }
        match upstream.read(&mut buf) {
            Ok(0) => {
                let _ = client.flush();
                let _ = client.shutdown(Shutdown::Write);
                session_stop.store(true, Ordering::Release);
                break;
            }
            Ok(n) => {
                last_io = Instant::now();
                if client.write_all(&buf[..n]).is_err() {
                    session_stop.store(true, Ordering::Release);
                    let _ = upstream.shutdown(Shutdown::Both);
                    break;
                }
                stats
                    .bytes_warden_to_client
                    .fetch_add(n as u64, Ordering::Release);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                if let Some(limit) = idle_timeout
                    && last_io.elapsed() >= limit
                {
                    session_stop.store(true, Ordering::Release);
                    let _ = client.shutdown(Shutdown::Both);
                    let _ = upstream.shutdown(Shutdown::Both);
                    break;
                }
                continue;
            }
            Err(_) => {
                session_stop.store(true, Ordering::Release);
                let _ = client.shutdown(Shutdown::Both);
                break;
            }
        }
    }
    session_stop.store(true, Ordering::Release);
    let _ = c2u.join();
}

// ===========================================================================
// Resumable Direct Attach Client (HTTP Upgrade & Raw Framed)
// ===========================================================================

/// Handshake acceptance metadata returned by [`DirectAttachClient::connect`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AttachHandshakeAck {
    pub session_id: u128,
    pub control_ipv6: Ipv6Addr,
    pub epoch: PlacementEpoch,
    pub server_ack_offset: u64,
    pub server_send_offset: u64,
}

/// Errors produced by [`DirectAttachClient`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirectAttachError {
    Rejected { code: u16, message: String },
    Stream(ControlStreamError),
}

impl fmt::Display for DirectAttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected { code, message } => {
                write!(f, "direct attach rejected ({code}): {message}")
            }
            Self::Stream(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for DirectAttachError {}

impl From<ControlStreamError> for DirectAttachError {
    fn from(e: ControlStreamError) -> Self {
        Self::Stream(e)
    }
}

impl From<io::Error> for DirectAttachError {
    fn from(e: io::Error) -> Self {
        Self::Stream(ControlStreamError::Io(e.to_string()))
    }
}

/// Resumable direct-attach client speaking either HTTP/1.1 Upgrade (`X-Rvisor-Attach-Ticket`)
/// or raw `RVAT` framed direct-attach handshakes against [`AttachProxy`].
pub struct DirectAttachClient {
    mode: AttachHandshakeMode,
    ticket: String,
    expected_job_id: Option<JobId>,
    expected_session_id: Option<u128>,
    expected_kind: Option<AttachTicketKind>,
    stream_state: ResumableByteStream,
    conn: Option<TcpStream>,
    pending_read: Vec<u8>,
    last_ack: Option<AttachHandshakeAck>,
}

impl DirectAttachClient {
    /// Creates a new resumable direct-attach client for `session_id` using `ticket`.
    pub fn new(
        mode: AttachHandshakeMode,
        session_id: u128,
        ticket: impl Into<String>,
        max_replay_bytes: usize,
    ) -> Self {
        Self {
            mode,
            ticket: ticket.into(),
            expected_job_id: None,
            expected_session_id: None,
            expected_kind: None,
            stream_state: ResumableByteStream::new(session_id, max_replay_bytes),
            conn: None,
            pending_read: Vec::new(),
            last_ack: None,
        }
    }

    /// Replace the signed attach ticket (for example, with a fresh ticket before reconnecting
    /// after an edge disconnect or live sandbox move).
    pub fn set_ticket(&mut self, ticket: impl Into<String>) {
        self.ticket = ticket.into();
    }

    /// Optionally assert `X-Rvisor-Job-Id` in the handshake.
    pub fn with_expected_job_id(mut self, job_id: JobId) -> Self {
        self.expected_job_id = Some(job_id);
        self
    }

    /// Optionally assert `X-Rvisor-Session-Id` in the handshake.
    pub fn with_expected_session_id(mut self, session_id: u128) -> Self {
        self.expected_session_id = Some(session_id);
        self
    }

    /// Optionally assert `X-Rvisor-Kind` in the handshake.
    pub fn with_expected_kind(mut self, kind: AttachTicketKind) -> Self {
        self.expected_kind = Some(kind);
        self
    }

    /// Connect or reconnect to `proxy_addr`, replaying any unacknowledged client bytes from
    /// `server_ack_offset` with zero loss and zero duplication.
    pub fn connect(
        &mut self,
        proxy_addr: SocketAddr,
    ) -> Result<AttachHandshakeAck, DirectAttachError> {
        let mut sock = TcpStream::connect_timeout(&proxy_addr, Duration::from_secs(5))?;
        let _ = sock.set_nodelay(true);
        let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));

        let client_ack_offset = self.stream_state.recv_next_offset();
        let client_send_offset = self.stream_state.send_next_offset();

        let (ack, leftover) = match self.mode {
            AttachHandshakeMode::HttpUpgrade => {
                self.send_http_upgrade(&mut sock, client_ack_offset, client_send_offset)?;
                read_http_upgrade_response(&mut sock)?
            }
            AttachHandshakeMode::RawFramed => {
                self.send_raw_handshake(&mut sock, client_ack_offset, client_send_offset)?;
                let ack = match ControlFrame::read_from(&mut sock)? {
                    ControlFrame::OpenAck {
                        session_id,
                        server_ack_offset,
                        server_send_offset,
                        control_ipv6,
                        epoch,
                    } => AttachHandshakeAck {
                        session_id,
                        control_ipv6,
                        epoch,
                        server_ack_offset,
                        server_send_offset,
                    },
                    ControlFrame::Error { code, message } => {
                        return Err(DirectAttachError::Rejected { code, message });
                    }
                    _ => {
                        return Err(DirectAttachError::Stream(
                            ControlStreamError::MalformedFrame,
                        ));
                    }
                };
                (ack, Vec::new())
            }
        };

        self.stream_state.apply_peer_ack(ack.server_ack_offset);
        let to_replay = self.stream_state.replay_from(ack.server_ack_offset)?;
        if !to_replay.is_empty() {
            ControlFrame::Data {
                seq_offset: ack.server_ack_offset,
                payload: to_replay,
            }
            .write_to(&mut sock)?;
        }

        self.conn = Some(sock);
        self.pending_read = leftover;
        self.last_ack = Some(ack);
        Ok(ack)
    }

    fn send_http_upgrade(
        &self,
        sock: &mut TcpStream,
        client_ack_offset: u64,
        client_send_offset: u64,
    ) -> io::Result<()> {
        let mut req = format!(
            "GET /attach HTTP/1.1\r\n\
             Host: attach.rvisor.internal\r\n\
             Connection: Upgrade\r\n\
             Upgrade: rvisor-attach\r\n\
             {ATTACH_TICKET_HEADER}: {}\r\n\
             {RESUME_OFFSET_HEADER}: {client_ack_offset}\r\n\
             {SEND_OFFSET_HEADER}: {client_send_offset}\r\n",
            self.ticket
        );
        if let Some(job_id) = self.expected_job_id {
            req.push_str(&format!(
                "{EXPECTED_JOB_ID_HEADER}: {}:{}\r\n",
                job_id.shard, job_id.sequence
            ));
        }
        if let Some(sid) = self.expected_session_id {
            req.push_str(&format!("{EXPECTED_SESSION_ID_HEADER}: {sid}\r\n"));
        }
        if let Some(kind) = self.expected_kind {
            let k = match kind {
                AttachTicketKind::Pty => "pty",
                AttachTicketKind::Exec => "exec",
            };
            req.push_str(&format!("{EXPECTED_KIND_HEADER}: {k}\r\n"));
        }
        req.push_str("\r\n");
        sock.write_all(req.as_bytes())?;
        sock.flush()
    }

    fn send_raw_handshake(
        &self,
        sock: &mut TcpStream,
        client_ack_offset: u64,
        client_send_offset: u64,
    ) -> io::Result<()> {
        let mut flags = 0u8;
        if self.expected_job_id.is_some() {
            flags |= RAW_FLAG_JOB_ID;
        }
        if self.expected_session_id.is_some() {
            flags |= RAW_FLAG_SESSION_ID;
        }
        if self.expected_kind.is_some() {
            flags |= RAW_FLAG_KIND;
        }
        let ticket_bytes = self.ticket.as_bytes();
        let ticket_len = u16::try_from(ticket_bytes.len()).unwrap_or(u16::MAX);

        let mut buf = Vec::with_capacity(24 + ticket_bytes.len() + 27);
        buf.extend_from_slice(&RAW_ATTACH_MAGIC);
        buf.push(RAW_ATTACH_VERSION);
        buf.push(flags);
        buf.extend_from_slice(&client_ack_offset.to_le_bytes());
        buf.extend_from_slice(&client_send_offset.to_le_bytes());
        buf.extend_from_slice(&ticket_len.to_le_bytes());
        buf.extend_from_slice(&ticket_bytes[..ticket_len as usize]);
        if let Some(job_id) = self.expected_job_id {
            buf.extend_from_slice(&job_id.to_le_bytes());
        }
        if let Some(sid) = self.expected_session_id {
            buf.extend_from_slice(&sid.to_le_bytes());
        }
        if let Some(kind) = self.expected_kind {
            buf.push(kind as u8);
        }
        sock.write_all(&buf)?;
        sock.flush()
    }

    /// Simulate an abrupt disconnect (client drop, edge restart, or live move cutover).
    pub fn disconnect(&mut self) {
        self.pending_read.clear();
        if let Some(s) = self.conn.take() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Enqueue outbound bytes into the resumable stream and send immediately if connected.
    pub fn send_bytes(&mut self, data: &[u8]) -> Result<u64, DirectAttachError> {
        let offset = self.stream_state.enqueue_outbound(data);
        if let Some(ref mut sock) = self.conn {
            ControlFrame::Data {
                seq_offset: offset,
                payload: data.to_vec(),
            }
            .write_to(sock)?;
        }
        Ok(offset)
    }

    /// Send a PTY resize event over the active connection.
    pub fn resize_pty(&mut self, cols: u16, rows: u16) -> Result<(), DirectAttachError> {
        let sock = self.conn.as_mut().ok_or_else(|| {
            DirectAttachError::Stream(ControlStreamError::Io("not connected".into()))
        })?;
        ControlFrame::ResizePty { cols, rows }.write_to(sock)?;
        Ok(())
    }

    /// Send a clean session close frame.
    pub fn close(&mut self, exit_code: i32) -> Result<(), DirectAttachError> {
        if let Some(ref mut sock) = self.conn {
            ControlFrame::Close { exit_code }.write_to(sock)?;
        }
        Ok(())
    }

    /// Read frames until `target_bytes` of fresh, deduplicated server bytes are collected.
    pub fn recv_exact_output(&mut self, target_bytes: usize) -> Result<Vec<u8>, DirectAttachError> {
        let mut collected = Vec::with_capacity(target_bytes);
        while collected.len() < target_bytes {
            let frame = self.read_next_frame()?;
            match frame {
                ControlFrame::Data {
                    seq_offset,
                    payload,
                } => {
                    let fresh = self.stream_state.receive_inbound(seq_offset, &payload)?;
                    collected.extend_from_slice(&fresh);
                    let ack_off = self.stream_state.recv_next_offset();
                    if let Some(ref mut sock) = self.conn {
                        ControlFrame::Ack {
                            ack_offset: ack_off,
                        }
                        .write_to(sock)?;
                    }
                }
                ControlFrame::Ack { ack_offset } => {
                    self.stream_state.apply_peer_ack(ack_offset);
                }
                ControlFrame::Error { code, message } => {
                    return Err(DirectAttachError::Rejected { code, message });
                }
                ControlFrame::Close { .. } => break,
                _ => {}
            }
        }
        Ok(collected)
    }

    fn read_next_frame(&mut self) -> Result<ControlFrame, DirectAttachError> {
        let sock = self.conn.as_mut().ok_or_else(|| {
            DirectAttachError::Stream(ControlStreamError::Io("not connected".into()))
        })?;
        if self.pending_read.is_empty() {
            return Ok(ControlFrame::read_from(sock)?);
        }
        let mut reader = PrefixedReader {
            prefix: &mut self.pending_read,
            inner: sock,
        };
        Ok(ControlFrame::read_from(&mut reader)?)
    }

    pub const fn recv_offset(&self) -> u64 {
        self.stream_state.recv_next_offset()
    }

    pub const fn send_offset(&self) -> u64 {
        self.stream_state.send_next_offset()
    }

    pub const fn last_ack(&self) -> Option<AttachHandshakeAck> {
        self.last_ack
    }
}

struct PrefixedReader<'a, R> {
    prefix: &'a mut Vec<u8>,
    inner: &'a mut R,
}

impl<R: Read> Read for PrefixedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.prefix.is_empty() {
            let n = buf.len().min(self.prefix.len());
            buf[..n].copy_from_slice(&self.prefix[..n]);
            self.prefix.drain(..n);
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

fn read_http_upgrade_response(
    sock: &mut TcpStream,
) -> Result<(AttachHandshakeAck, Vec<u8>), DirectAttachError> {
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let n = sock.read(&mut tmp)?;
        if n == 0 {
            return Err(DirectAttachError::Stream(ControlStreamError::Io(
                "EOF reading HTTP upgrade response".into(),
            )));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_http_header_end(&buf) {
            break pos;
        }
        if buf.len() > DEFAULT_MAX_HANDSHAKE_HEADER_BYTES {
            return Err(DirectAttachError::Stream(
                ControlStreamError::MalformedFrame,
            ));
        }
    };

    let head = std::str::from_utf8(&buf[..header_end - 4])
        .map_err(|_| DirectAttachError::Stream(ControlStreamError::MalformedFrame))?;
    let leftover = buf[header_end..].to_vec();

    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(DirectAttachError::Stream(
        ControlStreamError::MalformedFrame,
    ))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or(DirectAttachError::Stream(
            ControlStreamError::MalformedFrame,
        ))?;

    if status_code != 101 {
        let body_msg = String::from_utf8_lossy(&leftover).trim().to_owned();
        let message = if body_msg.is_empty() {
            status_line.to_owned()
        } else {
            body_msg
        };
        return Err(DirectAttachError::Rejected {
            code: status_code,
            message,
        });
    }

    let mut session_id: Option<u128> = None;
    let mut control_ipv6: Option<Ipv6Addr> = None;
    let mut epoch: Option<PlacementEpoch> = None;
    let mut server_ack_offset: u64 = 0;
    let mut server_send_offset: u64 = 0;

    for line in lines {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if name.eq_ignore_ascii_case(RESP_SESSION_ID_HEADER) {
            session_id = val.parse::<u128>().ok();
        } else if name.eq_ignore_ascii_case(RESP_CONTROL_IPV6_HEADER) {
            control_ipv6 = val.parse::<Ipv6Addr>().ok();
        } else if name.eq_ignore_ascii_case(RESP_PLACEMENT_EPOCH_HEADER) {
            epoch = val.parse::<u64>().ok().map(PlacementEpoch);
        } else if name.eq_ignore_ascii_case(RESP_SERVER_ACK_OFFSET_HEADER) {
            server_ack_offset = val.parse::<u64>().unwrap_or(0);
        } else if name.eq_ignore_ascii_case(RESP_SERVER_SEND_OFFSET_HEADER) {
            server_send_offset = val.parse::<u64>().unwrap_or(0);
        }
    }

    let ack = AttachHandshakeAck {
        session_id: session_id.ok_or(DirectAttachError::Stream(
            ControlStreamError::MalformedFrame,
        ))?,
        control_ipv6: control_ipv6.ok_or(DirectAttachError::Stream(
            ControlStreamError::MalformedFrame,
        ))?,
        epoch: epoch.ok_or(DirectAttachError::Stream(
            ControlStreamError::MalformedFrame,
        ))?,
        server_ack_offset,
        server_send_offset,
    };

    Ok((ack, leftover))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_job_id_and_session_tracker_bounded() {
        assert_eq!(parse_job_id_str("7:42").unwrap(), JobId::new(7, 42));
        assert!(parse_job_id_str("bad").is_err());

        let mut tr = SessionEpochTracker::new(2);
        let a1: SocketAddr = "127.0.0.1:1001".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:1002".parse().unwrap();
        assert_eq!(tr.record(1, PlacementEpoch(1), a1), (false, false));
        assert_eq!(tr.record(1, PlacementEpoch(1), a1), (true, false));
        assert_eq!(tr.record(1, PlacementEpoch(2), a2), (true, true));
        assert_eq!(tr.record(2, PlacementEpoch(1), a1), (false, false));
        // Evicts session 1 because cap == 2.
        assert_eq!(tr.record(3, PlacementEpoch(1), a1), (false, false));
        assert_eq!(tr.record(1, PlacementEpoch(2), a2), (false, false));
    }
}
