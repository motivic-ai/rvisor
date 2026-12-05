use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId, WorkerId};

use crate::address::{AddressConfig, IPPROTO_ICMP, IPPROTO_ICMPV6, TransportMeta};
use crate::nic::{NicFrame, NicPort};
use crate::policy::{
    DedicatedIngressIp, DeniedDestination, EgressBlock, EgressPolicy, ExportedSandboxState, IpCidr,
    StateTokenError, destination_key, is_ipv4_translation, is_special_protected_ip,
};
use crate::ratelimit::RateLimits;
use crate::tunnel::{TunnelCrypto, TunnelError};

// ============================================================================
// Optional Egress Sink (for observing or forwarding external packets in tests)
// ============================================================================

/// An outbound internet packet cleared by egress validation and egress policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EgressPacket {
    pub job_id: JobId,
    pub target_region_id: u16,
    pub payload: Vec<u8>,
}

/// Optional observer/sink notified whenever an external egress packet passes
/// validation and policy checks (in addition to UDP tunneling to configured edge nodes).
pub trait EgressSink: Send + Sync {
    fn on_egress(&self, pkt: EgressPacket);
}

/// In-memory capture sink for acceptance tests.
#[derive(Default)]
pub struct CaptureEgressSink {
    packets: Mutex<Vec<EgressPacket>>,
}

impl CaptureEgressSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take_all(&self) -> Vec<EgressPacket> {
        let mut guard = self.packets.lock().unwrap();
        std::mem::take(&mut *guard)
    }

    pub fn len(&self) -> usize {
        self.packets.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl EgressSink for CaptureEgressSink {
    fn on_egress(&self, pkt: EgressPacket) {
        self.packets.lock().unwrap().push(pkt);
    }
}

// ============================================================================
// Egress Uplink (where internet-bound packets leave when no edge carries them)
// ============================================================================

/// Takes the packets a sandbox sends to the internet, in place of the tunnel to an edge.
/// Replies come back through [`Switch::deliver_egress_return`].
pub trait EgressUplink: Send + Sync {
    /// One frame from `job_id` of `tenant_id` that passed source validation and egress
    /// policy. It may be a TCP GSO frame. Called on the dataplane thread with the switch's
    /// state lock held: it must not block or call back into the switch.
    fn send(&self, job_id: JobId, tenant_id: ProjectId, frame: NicFrame);

    /// `job_id` left this switch (unregistered or moved out). Same calling rules as `send`;
    /// no `send` for `job_id` follows unless it registers again.
    fn sandbox_removed(&self, job_id: JobId);

    /// `job_id` rolled back in-place under the same identity: drop and reset all active
    /// host TCP/UDP conntrack flows and guest stack state without unregistering the sandbox.
    /// Defaults to [`Self::sandbox_removed`], which tears down per-sandbox uplink state cleanly.
    fn sandbox_reset_flows(&self, job_id: JobId) {
        self.sandbox_removed(job_id);
    }

    /// Whether the uplink is alive and accepting frames. While `false`, the switch drops
    /// egress frames and counts them in [`SwitchStats::egress_uplink_down_drops`].
    fn is_running(&self) -> bool {
        true
    }
}

/// The return half of an [`EgressUplink`], implemented by [`Switch`].
pub trait EgressReturn: Send + Sync {
    /// Put `frame` on `job_id`'s NIC. A frame dropped by the receive rate limit is `Ok`.
    fn deliver(&self, job_id: JobId, frame: NicFrame) -> Result<(), ReturnError>;
}

/// Why [`EgressReturn::deliver`] did not put a frame on a NIC.
#[derive(Debug)]
pub enum ReturnError {
    /// The NIC is full: the frame, to be offered again.
    Full(NicFrame),
    /// The sandbox is not registered here or its lease has expired: the uplink drops (and
    /// resets) its flows, since it may already run elsewhere.
    Gone,
}

// ============================================================================
// Switch Configuration, Registration & Errors
// ============================================================================

/// Default maximum time a frame is held while waiting for a pending location fetch (ms).
pub const DEFAULT_LOCATION_HOLD_MS: u64 = 1_000;
/// Default per-source-sandbox cap on held frames waiting for pending location fetches.
pub const DEFAULT_LOCATION_HOLD_FRAMES_PER_SANDBOX: usize = 64;
/// Default per-source-sandbox cap on held frame payload bytes (256 KiB).
pub const DEFAULT_LOCATION_HOLD_BYTES_PER_SANDBOX: usize = 256 * 1024;
/// Default switch-wide cap on held frames waiting for pending location fetches.
pub const DEFAULT_LOCATION_HOLD_FRAMES_TOTAL: usize = 4_096;
/// Default switch-wide cap on held frame payload bytes (16 MiB).
pub const DEFAULT_LOCATION_HOLD_BYTES_TOTAL: usize = 16 * 1024 * 1024;

/// Configuration for a [`Switch`] instance.
#[derive(Clone)]
pub struct SwitchConfig {
    pub worker_id: WorkerId,
    pub region_id: u16,
    pub address_config: AddressConfig,
    pub tunnel_crypto: TunnelCrypto,
    /// Cluster/switch HMAC secret for policy state tokens (never exposed to wardens).
    pub policy_token_key: [u8; 32],
    /// Backstop TTL for cached location entries (ms).
    pub location_cache_ttl_ms: u64,
    /// How long a frame (or UDP DNS query) is held while a destination's location fetch is
    /// pending (ms). `0` disables holding, treating `Pending` as `Absent`.
    pub location_hold_ms: u64,
    /// Maximum held frames charged to any single source sandbox.
    pub location_hold_frames_per_sandbox: usize,
    /// Maximum held frame payload bytes charged to any single source sandbox.
    pub location_hold_bytes_per_sandbox: usize,
    /// Maximum held frames across the entire switch.
    pub location_hold_frames_total: usize,
    /// Maximum held frame payload bytes across the entire switch.
    pub location_hold_bytes_total: usize,
    /// Grace period during which the source switch forwards stragglers after `begin_move_out` (ms).
    pub straggler_grace_ms: u64,
    /// Maximum buffered frames per moving-in sandbox before target attach.
    pub target_move_buffer_cap: usize,
    /// Maximum TX frames drained per sandbox per poll cycle.
    pub tx_batch_size: usize,
    /// Maximum UDP tunnel datagrams processed per poll cycle.
    pub rx_batch_size: usize,
    /// How long [`Switch::run`] keeps polling after its last frame before it blocks in epoll.
    pub idle_spin: Duration,
    /// Region-id -> edge UDP tunnel address for outbound internet egress.
    pub edge_addrs: HashMap<u16, SocketAddr>,
    /// Fallback edge address when a region has no dedicated mapping.
    pub default_edge_addr: Option<SocketAddr>,
    /// Edge to send a reply to when no peer was learned for its edge-ingress address.
    pub edge_ingress_reply_addr: Option<SocketAddr>,
    /// Exact tunnel addresses of edge nodes permitted to send edge-only data frames.
    pub authenticated_edges: HashSet<SocketAddr>,
    /// Hand consecutive tunnel `Data` datagrams to one destination to the transport together
    /// ([`TunnelTransport::send_segments`]: one `UDP_SEGMENT` send on `UdpTunnelTransport`).
    /// They are queued only within one TX batch, tunnel RX batch or move-out, and sent at its
    /// end, so nothing waits for later traffic. Default on (`rvisor-infra-edge`
    /// `BENCHMARKS.md` section 14).
    pub tunnel_tx_gso: bool,
    /// Destinations refused to every sandbox before its policy is consulted, whatever its rules
    /// or learned DNS allowances say: the worker's own listen address, the control-plane
    /// addresses it dials, an operator's management ranges. See [`Self::deny_egress`].
    pub egress_denied: Vec<DeniedDestination>,
    /// Metadata, link-local, loopback and unspecified destinations
    /// ([`is_special_protected_ip`]) are refused the same way; an operator may open ranges of
    /// them here. No tenant rule can.
    pub special_egress_allow: Vec<IpCidr>,
}

impl SwitchConfig {
    /// Refuse `destination` (a `SocketAddr` for one port, an [`IpCidr`] for every port) to
    /// every sandbox, before and whatever its policy.
    pub fn deny_egress(&mut self, destination: impl Into<DeniedDestination>) -> &mut Self {
        self.egress_denied.push(destination.into());
        self
    }

    /// Why egress to `parsed`'s destination is refused regardless of the sandbox's policy, if it
    /// is. The switch runs this on every external egress packet before the policy.
    pub fn refused_egress(&self, parsed: &crate::address::ParsedIpPacket) -> Option<EgressRefusal> {
        // A port entry lets through only what is provably elsewhere: whole TCP or UDP to
        // another port, or ICMP (an echo or error to a control address opens nothing). A port
        // the switch cannot read (fragments, malformed headers, IPv6 extension headers, other
        // protocols) is refused.
        let port = match parsed.transport {
            TransportMeta::Tcp { dst_port, .. } | TransportMeta::Udp { dst_port, .. }
                if !parsed.is_non_first_fragment =>
            {
                Some(dst_port)
            }
            _ => None,
        };
        let icmp = port.is_none()
            && !parsed.is_non_first_fragment
            && matches!(parsed.proto, IPPROTO_ICMP | IPPROTO_ICMPV6);
        let key = destination_key(parsed.dst_ip);
        let denied = self.egress_denied.iter().any(|d| {
            d.covers(key)
                && d.port()
                    .is_none_or(|p| !icmp && port.is_none_or(|q| q == p))
        });
        if denied {
            return Some(EgressRefusal::Denied);
        }
        let ip = match parsed.dst_ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(parsed.dst_ip, IpAddr::V4),
            v4 => v4,
        };
        let protected = match ip {
            IpAddr::V6(v6) => is_special_protected_ip(ip) || is_ipv4_translation(v6),
            IpAddr::V4(_) => is_special_protected_ip(ip),
        };
        (protected && !self.special_egress_allow.iter().any(|c| c.contains(ip)))
            .then_some(EgressRefusal::ProtectedRange)
    }

    pub(crate) fn validate_tunnel_addr(&self, local_addr: SocketAddr) -> Result<(), SwitchError> {
        fn canonical(addr: SocketAddr) -> SocketAddr {
            match addr.ip().to_canonical() {
                IpAddr::V4(ip) => (ip, addr.port()).into(),
                IpAddr::V6(_) => addr,
            }
        }

        let local = canonical(local_addr);
        for &edge in &self.authenticated_edges {
            if canonical(edge) == local {
                return Err(SwitchError::OwnTunnelEdge(edge));
            }
        }
        Ok(())
    }

    /// Construct a sensible default configuration for `worker_id` in `region_id`.
    pub fn new(
        worker_id: WorkerId,
        region_id: u16,
        inter_region_key: [u8; 32],
        policy_token_key: [u8; 32],
    ) -> Self {
        Self {
            worker_id,
            region_id,
            address_config: AddressConfig::default(),
            tunnel_crypto: TunnelCrypto {
                inter_region_key,
                inter_region_key_id: 0,
                intra_region_key: None,
            },
            policy_token_key,
            location_cache_ttl_ms: 30_000,
            location_hold_ms: DEFAULT_LOCATION_HOLD_MS,
            location_hold_frames_per_sandbox: DEFAULT_LOCATION_HOLD_FRAMES_PER_SANDBOX,
            location_hold_bytes_per_sandbox: DEFAULT_LOCATION_HOLD_BYTES_PER_SANDBOX,
            location_hold_frames_total: DEFAULT_LOCATION_HOLD_FRAMES_TOTAL,
            location_hold_bytes_total: DEFAULT_LOCATION_HOLD_BYTES_TOTAL,
            straggler_grace_ms: 10_000,
            target_move_buffer_cap: 4096,
            tx_batch_size: 64,
            rx_batch_size: 256,
            idle_spin: Duration::ZERO,
            edge_addrs: HashMap::new(),
            default_edge_addr: None,
            edge_ingress_reply_addr: None,
            authenticated_edges: HashSet::new(),
            tunnel_tx_gso: true,
            egress_denied: Vec::new(),
            special_egress_allow: Vec::new(),
        }
    }
}

/// Why [`SwitchConfig::refused_egress`] refuses a destination.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EgressRefusal {
    /// On [`SwitchConfig::egress_denied`].
    Denied,
    /// Metadata, link-local, loopback or unspecified, not opened by
    /// [`SwitchConfig::special_egress_allow`].
    ProtectedRange,
}

/// Optional switch-learned state passed by `rvisor-worker` during registration
/// after a switch restart or sandbox migration.
#[derive(Clone, Debug)]
pub enum ImportedSandboxState {
    /// Opaque HMAC-SHA256 authenticated token produced by [`Switch::export_sealed_sandbox_state`].
    SealedToken(Vec<u8>),
    /// Plain exported state held directly in memory by `rvisor-worker` across a switch restart.
    WorkerHeld(ExportedSandboxState),
}

/// Worker-authoritative registration for one sandbox.
///
/// Constructed exclusively by `rvisor-worker` from the control-plane spawn push
/// and spec blob; the warden supplies nothing the switch trusts.
pub struct SandboxRegistration {
    pub job_id: JobId,
    pub tenant_id: ProjectId,
    pub network_id: u64,
    pub epoch: PlacementEpoch,
    /// Monotonic lease deadline in milliseconds; switch fences immediately once `now_ms >= deadline`.
    pub lease_deadline_ms: u64,
    pub egress_blocks: Vec<EgressBlock>,
    pub dedicated_ingress_ips: Vec<DedicatedIngressIp>,
    pub egress_policy: EgressPolicy,
    pub rate_limits: RateLimits,
    pub nic: Arc<dyn NicPort>,
    pub imported_state: Option<ImportedSandboxState>,
}

/// Errors returned by [`Switch`] control operations.
#[derive(Debug)]
pub enum SwitchError {
    InvalidConfig(&'static str),
    OwnTunnelEdge(SocketAddr),
    SandboxAlreadyRegistered(JobId),
    SandboxNotFound(JobId),
    StaleEpoch {
        current: PlacementEpoch,
        requested: PlacementEpoch,
    },
    MoveInNotPrepared(JobId),
    MoveInMismatch(&'static str),
    InvalidStateToken(StateTokenError),
    Tunnel(TunnelError),
    Io(std::io::Error),
}

impl core::fmt::Display for SwitchError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid switch config: {msg}"),
            Self::OwnTunnelEdge(addr) => {
                write!(
                    f,
                    "--net-edge value `{addr}` matches the serving tunnel address"
                )
            }
            Self::SandboxAlreadyRegistered(id) => {
                write!(f, "sandbox {}-{} already registered", id.shard, id.sequence)
            }
            Self::SandboxNotFound(id) => {
                write!(f, "sandbox {}-{} not registered", id.shard, id.sequence)
            }
            Self::StaleEpoch { current, requested } => {
                write!(
                    f,
                    "stale placement epoch: requested {} <= current {}",
                    requested.0, current.0
                )
            }
            Self::MoveInNotPrepared(id) => {
                write!(
                    f,
                    "move-in not prepared for sandbox {}-{}",
                    id.shard, id.sequence
                )
            }
            Self::MoveInMismatch(msg) => write!(f, "move-in registration mismatch: {msg}"),
            Self::InvalidStateToken(e) => write!(f, "invalid policy state token: {e}"),
            Self::Tunnel(e) => write!(f, "tunnel error: {e}"),
            Self::Io(e) => write!(f, "switch event loop: {e}"),
        }
    }
}

impl std::error::Error for SwitchError {}

/// Summary returned by [`Switch::begin_move_out`].
#[derive(Clone, Debug)]
pub struct MoveOutSummary {
    pub drained_frames: usize,
    pub exported_state: ExportedSandboxState,
    pub sealed_state_token: Vec<u8>,
}

/// Summary returned by [`Switch::attach_moved_sandbox`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MoveInSummary {
    pub sandbox_ipv6: Ipv6Addr,
    pub delivered_buffered_frames: usize,
}

/// Snapshot of dataplane counters for observability and acceptance verification.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SwitchStats {
    pub local_forwarded_frames: u64,
    /// Frames forwarded (locally or into the tunnel) allowed only by a shared mesh.
    pub mesh_forwarded_frames: u64,
    pub tunnel_tx_datagrams: u64,
    /// Tunnel datagrams handed to the transport that it did not send (across batched runs,
    /// unbatched data sends, and control frames such as `Moved`). Every datagram handed to the
    /// transport is counted in either [`Self::tunnel_tx_datagrams`] or this counter.
    ///
    /// The forwarding counters ([`Self::mesh_forwarded_frames`],
    /// [`Self::egress_forwarded_datagrams`], [`Self::move_out_stragglers_forwarded`] and the
    /// like) record routing decisions, in frames, whether or not the tunnel send that follows
    /// succeeds. For datagrams the transport accepted, read [`Self::tunnel_tx_datagrams`].
    pub tunnel_tx_failed_datagrams: u64,
    /// Sends that handed the transport more than one tunnel datagram ([`SwitchConfig::tunnel_tx_gso`]).
    pub tunnel_tx_batched_sends: u64,
    pub tunnel_rx_datagrams: u64,
    pub gso_segments_emitted: u64,
    pub gro_frames_delivered: u64,
    pub egress_forwarded_datagrams: u64,
    /// Allowed egress datagrams discarded without an uplink, outbound edge, or egress sink.
    pub egress_no_route_drops: u64,
    /// Frames handed to the [`EgressUplink`].
    pub egress_uplink_frames: u64,
    /// Frames dropped because the attached [`EgressUplink`] was not running.
    pub egress_uplink_down_drops: u64,
    /// Frames the uplink returned that reached a sandbox's NIC.
    pub egress_return_frames: u64,
    /// Frames the uplink returned for a sandbox that is not registered.
    pub egress_return_drops: u64,
    pub dns_queries_handled: u64,
    /// Internal short-alias DNS queries (`<alias>.rvisor.internal`) answered `NXDOMAIN` because
    /// they matched different reachable jobs across the asker's home network and meshes.
    pub dns_ambiguous_alias: u64,
    /// TCP/53 internal DNS queries answered `SERVFAIL` because a job location they needed was
    /// pending.
    pub dns_pending_servfail: u64,
    pub control_endpoint_delivered: u64,
    pub control_prefix_drops: u64,
    pub unauthenticated_control_drops: u64,
    pub unauthenticated_dedicated_ingress_drops: u64,
    pub unauthenticated_egress_return_drops: u64,
    /// Data carrying an edge-ingress source address with none of the four edge-only flags.
    pub unflagged_edge_ingress_source_drops: u64,
    pub edge_ingress_delivered: u64,
    pub edge_ingress_unauthenticated_drops: u64,
    pub edge_ingress_invalid_drops: u64,
    pub edge_ingress_moved_notified: u64,
    pub edge_ingress_reply_forwarded: u64,
    pub edge_ingress_reply_fallback_sends: u64,
    pub edge_ingress_reply_syn_drops: u64,
    pub edge_ingress_reply_proto_drops: u64,
    pub edge_ingress_reply_unknown_peer_drops: u64,
    pub cross_tenant_drops: u64,
    pub spoofed_egress_drops: u64,
    pub egress_policy_drops: u64,
    /// Egress to a [`SwitchConfig::egress_denied`] destination, refused before the policy.
    pub egress_denied_destination_drops: u64,
    /// Egress to a metadata, link-local, loopback or unspecified destination, refused before
    /// the policy.
    pub egress_protected_range_drops: u64,
    /// Sandbox-to-sandbox frames dropped because the destination job was not local, not cached,
    /// and [`LocationLookup::lookup_or_pending`] returned [`LocationAnswer::Absent`] (or
    /// [`LocationAnswer::Pending`] with holding disabled).
    pub location_miss_drops: u64,
    /// Frames (sandbox-to-sandbox data or UDP DNS queries) admitted to the location hold queue
    /// while a destination fetch was pending.
    pub location_held_frames: u64,
    /// Held frames released and forwarded (or UDP DNS queries answered) once their pending
    /// location settled before the hold deadline.
    pub location_hold_released: u64,
    /// Held frames whose hold deadline passed before settlement (data frames dropped; UDP DNS
    /// queries re-processed once with `Pending` treated as `Absent`).
    pub location_hold_expired_drops: u64,
    /// Frames dropped on arrival because a per-sandbox or switch-wide hold budget was full.
    pub location_hold_overflow_drops: u64,
    /// Held frames dropped because their source sandbox left this switch (`unregister_sandbox`,
    /// `close_and_unregister_sandbox`, `begin_move_out`, or live-upgrade handover), or because a
    /// checked-out item was cleaned up while unwinding a panic in a lookup/resolver callback.
    pub location_hold_unregister_drops: u64,
    pub stale_epoch_drops: u64,
    pub lease_fenced_drops: u64,
    pub rate_limited_drops: u64,
    /// External egress frames dropped by per-sandbox egress bandwidth throttling.
    pub egress_bandwidth_throttled_drops: u64,
    /// Total bytes of external egress frames dropped by per-sandbox egress bandwidth throttling.
    pub egress_bandwidth_throttled_bytes: u64,
    pub crypto_auth_drops: u64,
    /// Tunnel socket receive errors other than would-block.
    pub tunnel_recv_errors: u64,
    pub moved_control_sent: u64,
    pub moved_control_received: u64,
    pub move_out_drained_frames: u64,
    pub move_out_stragglers_forwarded: u64,
    pub move_in_buffered_frames: u64,
    pub move_in_delivered_frames: u64,
    /// In-place sandbox rollbacks handled without unregistering the sandbox.
    pub sandbox_rollbacks_in_place: u64,
    /// Passes through [`Switch::run`]'s loop; flat while the switch is idle.
    pub loop_passes: u64,
}
