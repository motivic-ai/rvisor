use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_infra_svid::AttachTicketKind;
use rvisor_protocol::{PlacementEpoch, ProjectId};

use crate::control_stream::DEFAULT_CONTROL_PREFIX_48;

/// HTTP header carrying the client's last acknowledged server byte offset (`client_ack_offset`).
pub const RESUME_OFFSET_HEADER: &str = "X-Rvisor-Resume-Offset";
/// HTTP header carrying the client's next outbound byte offset (`client_send_offset`).
pub const SEND_OFFSET_HEADER: &str = "X-Rvisor-Send-Offset";
/// Optional HTTP header asserting the expected target `JobId`, in its text form.
pub const EXPECTED_JOB_ID_HEADER: &str = "X-Rvisor-Job-Id";
/// Optional HTTP header asserting the expected `session_id` (`u128`).
pub const EXPECTED_SESSION_ID_HEADER: &str = "X-Rvisor-Session-Id";
/// Optional HTTP header asserting the expected stream kind (`pty` or `exec`).
pub const EXPECTED_KIND_HEADER: &str = "X-Rvisor-Kind";

/// HTTP response header returning the authenticated session identifier.
pub const RESP_SESSION_ID_HEADER: &str = "X-Rvisor-Session-Id";
/// HTTP response header returning the server's highest contiguous received client byte offset.
pub const RESP_SERVER_ACK_OFFSET_HEADER: &str = "X-Rvisor-Server-Ack-Offset";
/// HTTP response header returning the server's outbound replay start offset.
pub const RESP_SERVER_SEND_OFFSET_HEADER: &str = "X-Rvisor-Server-Send-Offset";

/// 4-byte magic prefix for raw framed direct-attach handshakes.
pub const RAW_ATTACH_MAGIC: [u8; 4] = *b"RVAT";
pub(super) const RAW_ATTACH_VERSION: u8 = 1;
pub(super) const RAW_FLAG_JOB_ID: u8 = 1 << 0;
pub(super) const RAW_FLAG_SESSION_ID: u8 = 1 << 1;
pub(super) const RAW_FLAG_KIND: u8 = 1 << 2;

/// Default maximum HTTP upgrade header block size (16 KiB).
pub const DEFAULT_MAX_HANDSHAKE_HEADER_BYTES: usize = 16 * 1024;
/// Default cap on tracked session epochs for move-cutover accounting.
pub const DEFAULT_MAX_TRACKED_SESSIONS: usize = 65_536;
/// Default cap on concurrent active attach proxy connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 1024;

/// Relay poll slice used so active connections observe `shutdown()` promptly without leaking threads.
pub(super) const RELAY_POLL_SLICE: Duration = Duration::from_millis(100);

/// Handshake wire mode supported by [`super::AttachProxy`] and [`super::DirectAttachClient`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AttachHandshakeMode {
    /// HTTP/1.1 `Upgrade: rvisor-attach` with `X-Rvisor-Attach-Ticket` header,
    /// followed by `ControlFrame` binary framing after `101 Switching Protocols`.
    HttpUpgrade,
    /// Compact binary `RVAT` framed handshake carrying the signed `AttachTicket` string,
    /// followed by `ControlFrame::OpenAck` and `ControlFrame` binary framing.
    RawFramed,
}

/// Configuration for [`super::AttachProxy`].
#[derive(Clone)]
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
    pub expected_tenant_id: Option<ProjectId>,
    /// Optional expected `kind` (`Pty` or `Exec`) enforced against `AttachTicketClaims::kind`.
    pub expected_kind: Option<AttachTicketKind>,
    /// When `true` (default), requires `claims.epoch == loc.epoch` (fences stale pre-move tickets).
    pub strict_epoch_match: bool,
}

impl fmt::Debug for AttachProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachProxyConfig")
            .field("listen_addr", &self.listen_addr)
            .field("control_prefix_48", &self.control_prefix_48)
            .field("warden_auth_key", &"<redacted>")
            .field("connect_timeout", &self.connect_timeout)
            .field("handshake_timeout", &self.handshake_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field(
                "max_handshake_header_bytes",
                &self.max_handshake_header_bytes,
            )
            .field("max_tracked_sessions", &self.max_tracked_sessions)
            .field("expected_target_addr", &self.expected_target_addr)
            .field("expected_tenant_id", &self.expected_tenant_id)
            .field("expected_kind", &self.expected_kind)
            .field("strict_epoch_match", &self.strict_epoch_match)
            .finish()
    }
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

/// Lock-free atomic statistics exported by [`super::AttachProxy`].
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
pub(super) struct SessionEpochTracker {
    cap: usize,
    entries: HashMap<u128, (PlacementEpoch, SocketAddr)>,
    order: VecDeque<u128>,
}

impl SessionEpochTracker {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Record `(epoch, worker_addr)` for `session_id`, returning `(was_seen, is_move_cutover)`.
    pub(super) fn record(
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
