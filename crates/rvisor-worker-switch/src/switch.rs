//! Core per-machine virtual switch (`Switch`): worker-authoritative registration,
//! same-worker GSO-preserving fast path, cross-worker & inter-region UDP tunnels
//! with inner GSO/GRO, tenant isolation, control-endpoint prefix isolation,
//! egress source validation & policy, DNS proxy, token-bucket rate limiting,
//! inline monotonic lease fencing, and L4 live-migration cutover.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::os::fd::BorrowedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Registry, Token, Waker};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId, WorkerId};

use crate::address::{
    AddressConfig, IPPROTO_ICMP, IPPROTO_ICMPV6, TransportMeta, parse_ip_packet,
    parse_ip_packet_with_gso, tcp_flags,
};
use crate::dns::{AliasDirectory, DnsProxy, TcpDnsTable, UpstreamResolver, build_udp_dns_reply};
use crate::gso::{GroTable, segment_tcp_gso};
use crate::hold::{HeldItem, HeldPayload, HoldKey, HoldLimits, HoldQueue};
use crate::location::{
    LocationAnswer, LocationCache, LocationEntry, LocationLookup, MESH_ID_BIT, MeshMemberships,
    MeshNames, MeshSet,
};
use crate::nic::{NicFrame, NicFrameFlags, NicPort, TxWake, VirtNicFrameHeader};
use crate::policy::{
    DedicatedIngressIp, DeniedDestination, EgressBlock, EgressDecision, EgressPolicy,
    ExportedSandboxState, IpCidr, SandboxPolicyEngine, StateTokenError, destination_key,
    is_ipv4_translation, is_special_protected_ip, seal_sandbox_state, unseal_sandbox_state,
    validate_egress_source,
};
use crate::ratelimit::{RateLimits, SandboxRateLimiter};
use crate::tunnel::{
    MAX_GSO_BYTES, MAX_GSO_SEGMENTS, MovedPayload, NonceGenerator, TUNNEL_PROTOCOL_VERSION,
    TunnelCrypto, TunnelError, TunnelFlags, TunnelHeader, TunnelMessageType, TunnelTransport,
    decode_tunnel_datagram, encode_tunnel_datagram,
};

// ============================================================================
// Monotonic Clock Abstraction
// ============================================================================

/// Monotonic millisecond clock used for lease fencing, DNS TTLs, rate limits,
/// location-cache expiry, and cutover straggler grace periods.
pub trait MonotonicClock: Send + Sync {
    /// Current monotonic time in milliseconds.
    fn now_ms(&self) -> u64;
}

/// Real monotonic clock backed by [`std::time::Instant`].
pub struct SystemMonotonicClock {
    epoch: Instant,
}

impl Default for SystemMonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemMonotonicClock {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

impl MonotonicClock for SystemMonotonicClock {
    #[inline]
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }
}

/// Deterministic manual monotonic clock for unit and acceptance tests.
pub struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    pub const fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_ms),
        }
    }

    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        self.now_ms.fetch_add(delta_ms, Ordering::AcqRel) + delta_ms
    }

    pub fn set_ms(&self, ms: u64) {
        self.now_ms.store(ms, Ordering::Release);
    }
}

impl MonotonicClock for ManualClock {
    #[inline]
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }
}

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
    fn send(&self, job_id: JobId, tenant_id: TenantId, frame: NicFrame);

    /// `job_id` left this switch (unregistered or moved out). Same calling rules as `send`;
    /// no `send` for `job_id` follows unless it registers again.
    fn sandbox_removed(&self, job_id: JobId);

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
    pub tenant_id: TenantId,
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
    pub crypto_auth_drops: u64,
    /// Tunnel socket receive errors other than would-block.
    pub tunnel_recv_errors: u64,
    pub moved_control_sent: u64,
    pub moved_control_received: u64,
    pub move_out_drained_frames: u64,
    pub move_out_stragglers_forwarded: u64,
    pub move_in_buffered_frames: u64,
    pub move_in_delivered_frames: u64,
    /// Passes through [`Switch::run`]'s loop; flat while the switch is idle.
    pub loop_passes: u64,
}

// ============================================================================
// Internal Switch State
// ============================================================================

#[derive(PartialEq)]
enum EdgeSender {
    ListedEdge,
    MigrationSource,
}

struct LocalSandbox {
    /// Authorized previous worker and exclusive deadline on this switch's clock.
    migration_source: Option<(SocketAddr, u64)>,
    job_id: JobId,
    /// Monotonic per-switch registration generation, assigned on every `insert_sandbox` so
    /// held frames from an earlier registration are never delivered to a re-registered job.
    registration_gen: u64,
    tenant_id: TenantId,
    environment_id: u32,
    network_id: u64,
    mesh_ids: MeshSet,
    mesh_names: MeshNames,
    epoch: PlacementEpoch,
    ipv6: Ipv6Addr,
    lease_deadline_ms: u64,
    /// Whether the attached [`EgressUplink`] has already been told this sandbox's lease expired.
    lease_expired_notified: bool,
    egress_blocks: Vec<EgressBlock>,
    dedicated_ingress_ips: Vec<DedicatedIngressIp>,
    policy_engine: SandboxPolicyEngine,
    tx_limiter: SandboxRateLimiter,
    rx_limiter: SandboxRateLimiter,
    gro: GroTable,
    tcp_dns: TcpDnsTable,
    nic: Arc<dyn NicPort>,
    /// Event-loop token of `nic`'s TX wake fd; `None` when the port has no fd and is polled.
    token: Option<Token>,
    /// Queued on [`Switch::run`]'s ready list.
    scheduled: bool,
}

struct MovingOutEntry {
    /// Previous worker and its original attach deadline if this job moved twice.
    migration_source: Option<(SocketAddr, u64)>,
    tenant_id: TenantId,
    environment_id: u32,
    network_id: u64,
    mesh_ids: MeshSet,
    target_worker_id: WorkerId,
    target_addr: SocketAddr,
    target_region_id: u16,
    new_epoch: PlacementEpoch,
    grace_until_ms: u64,
}

struct PendingMoveIn {
    expected_epoch: PlacementEpoch,
    environment_id: u32,
    network_id: u64,
    mesh_ids: MeshSet,
    mesh_names: MeshNames,
    authorized_source: Option<SocketAddr>,
    buffered: VecDeque<NicFrame>,
    cap: usize,
}

/// Maximum edge-ingress peer mappings remembered by a switch (one per edge, not per connection).
pub const MAX_EDGE_INGRESS_PEERS: usize = 64;

#[derive(Default)]
struct EdgeIngressPeers {
    entries: HashMap<Ipv6Addr, (SocketAddr, u64)>,
    seq: u64,
}

impl EdgeIngressPeers {
    fn record(&mut self, edge_ip: Ipv6Addr, peer_addr: SocketAddr) {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        if let Some(entry) = self.entries.get_mut(&edge_ip) {
            *entry = (peer_addr, seq);
            return;
        }
        if self.entries.len() >= MAX_EDGE_INGRESS_PEERS
            && let Some(&oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, s))| *s)
                .map(|(ip, _)| ip)
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(edge_ip, (peer_addr, seq));
    }

    fn get(&self, edge_ip: Ipv6Addr) -> Option<SocketAddr> {
        self.entries.get(&edge_ip).map(|&(addr, _)| addr)
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Sentinel stored in [`Switch::earliest_hold_deadline_ms`] when `hold_queue` is empty.
const NO_HOLD_DEADLINE_MS: u64 = u64::MAX;

/// Maximum hold deadline assigned to an item so it can never equal [`NO_HOLD_DEADLINE_MS`].
const MAX_HOLD_DEADLINE_MS: u64 = u64::MAX - 1;

/// Minimum bound on the number of distinct wait keys buffered in [`SettledWaiters`].
const MIN_SETTLED_LOCATIONS_CAP: usize = 1024;

/// Bounded set of wait keys (location job IDs or `(network_id, alias)` pairs) whose background
/// fetch settled since the dataplane last drained it.
///
/// Holds at most `max(location_hold_frames_total, 1024)` keys. When an insert would exceed that
/// cap, `overflowed` is set instead and further inserts are skipped until the next drain. When
/// `process_location_holds` sees `overflowed`, it treats every key that currently has held
/// items in `HoldQueue` as settled for that pass (at most `location_hold_frames_total` of them),
/// then clears both `overflowed` and `keys`. This is correct because a settle notification only
/// tells the dataplane to look again, and looking again at a key that has not settled simply holds
/// the item again under its original deadline.
#[derive(Default)]
struct SettledWaiters {
    keys: HashSet<HoldKey>,
    overflowed: bool,
}

/// RAII guard owning a checked-out [`HoldQueue`] slot index across off-lock release work.
///
/// Normal paths disarm this guard under `self.state` via [`Self::finish`] or [`Self::rehold`].
/// If a trait callback (`LocationLookup`, `AliasDirectory`, `UpstreamResolver`) panics while an
/// item is checked out, `Drop` acquires `self.state` (tolerating mutex poison), finishes the item
/// as dropped, counts it in [`SwitchStats::location_hold_unregister_drops`], and re-syncs
/// [`Switch::earliest_hold_deadline_ms`] so later items still expire and [`Switch::run`] cannot
/// spin on a wedged FIFO head.
struct CheckedOutHoldGuard<'a> {
    switch: &'a Switch,
    idx: Option<usize>,
}

impl<'a> CheckedOutHoldGuard<'a> {
    fn new(switch: &'a Switch, idx: usize) -> Self {
        Self {
            switch,
            idx: Some(idx),
        }
    }

    fn finish(mut self, st: &mut SwitchState) {
        if let Some(idx) = self.idx.take() {
            st.hold_queue.finish_checked_out(idx);
            self.switch.sync_earliest_hold_deadline(st);
        }
    }

    fn rehold(mut self, st: &mut SwitchState, item: HeldItem, prepend_dst: bool) {
        if let Some(idx) = self.idx.take() {
            st.hold_queue.rehold_checked_out(idx, item, prepend_dst);
            self.switch.sync_earliest_hold_deadline(st);
        }
    }
}

impl Drop for CheckedOutHoldGuard<'_> {
    fn drop(&mut self) {
        if let Some(idx) = self.idx.take() {
            let mut st = self.switch.state.lock().unwrap_or_else(|e| e.into_inner());
            st.hold_queue.finish_checked_out(idx);
            st.stats.location_hold_unregister_drops += 1;
            self.switch.sync_earliest_hold_deadline(&st);
        }
    }
}

enum HeldUdpDns<'a> {
    /// Settled before deadline; slot owned by `guard` remains pinned in `hold_queue`'s FIFO until
    /// finalized or re-held.
    Settled {
        guard: CheckedOutHoldGuard<'a>,
        waiting_on: HoldKey,
        deadline_ms: u64,
    },
    /// Popped from `hold_queue` at its deadline; re-processed once with `Pending` treated as
    /// `Absent` to emit the late negative answer.
    Expired,
}

struct SwitchState {
    sandboxes: HashMap<JobId, LocalSandbox>,
    next_registration_gen: u64,
    moving_out: HashMap<JobId, MovingOutEntry>,
    pending_move_in: HashMap<JobId, PendingMoveIn>,
    location_cache: LocationCache,
    hold_queue: HoldQueue,
    edge_ingress_peers: EdgeIngressPeers,
    stats: SwitchStats,
    next_token: usize,
    tokens: HashMap<Token, JobId>,
    /// Sandboxes registered since the event loop last looked; their TX rings are not armed yet.
    kicked: HashSet<JobId>,
    /// Sandboxes whose port has no wake fd, served on every loop pass.
    polled: HashSet<JobId>,
}

const WAKER_TOKEN: Token = Token(0);
const TUNNEL_TOKEN: Token = Token(1);
const FIRST_SANDBOX_TOKEN: usize = 2;

/// Tunnel datagrams queued for one [`TunnelTransport::send_segments`]: consecutive datagrams
/// to `dst`, each `seg` bytes except a shorter last one, which closes the run.
#[derive(Default)]
struct TunnelTxRun {
    dst: Option<SocketAddr>,
    seg: usize,
    count: usize,
    closed: bool,
    buf: Vec<u8>,
}

impl TunnelTxRun {
    fn fits(&self, dst: SocketAddr, len: usize) -> bool {
        self.dst == Some(dst)
            && !self.closed
            && len <= self.seg
            && self.count < MAX_GSO_SEGMENTS
            && self.buf.len() + len <= MAX_GSO_BYTES
    }

    fn push(&mut self, dst: SocketAddr, datagram: &[u8]) {
        if self.count == 0 {
            self.dst = Some(dst);
            self.seg = datagram.len();
        } else if datagram.len() < self.seg {
            self.closed = true;
        }
        self.buf.extend_from_slice(datagram);
        self.count += 1;
    }
}

/// Idle wait of [`Switch::run`] while any port or the transport has no wake fd.
const POLLED_PORT_INTERVAL: Duration = Duration::from_millis(1);

// ============================================================================
// Switch Public Engine
// ============================================================================

/// Per-machine virtual switch daemon/library (`rvisor-worker-switch`).
pub struct Switch {
    config: SwitchConfig,
    transport: Arc<dyn TunnelTransport>,
    locations: Arc<dyn LocationLookup>,
    aliases: Arc<dyn AliasDirectory>,
    upstream_dns: Arc<dyn UpstreamResolver>,
    clock: Arc<dyn MonotonicClock>,
    egress_sink: Option<Arc<dyn EgressSink>>,
    egress_uplink: OnceLock<Arc<dyn EgressUplink>>,
    nonce_gen: NonceGenerator,
    state: Mutex<SwitchState>,
    /// Wait keys (location job IDs or `(network_id, alias)` pairs) whose background fetch settled
    /// since the dataplane last drained them. Guarded by its own leaf mutex so
    /// [`Switch::on_location_settled`] and [`Switch::on_alias_settled`] never block on the
    /// dataplane's `state` lock. Bounded to `max(location_hold_frames_total, 1024)` keys with an
    /// overflow fallback; replaced with an empty set (`std::mem::take`) on every drain.
    settled_waiters: Mutex<SettledWaiters>,
    /// Set by [`Switch::on_location_settled`] / [`Switch::on_alias_settled`] under
    /// `settled_waiters` and cleared under `settled_waiters` on drain (or retirement) so
    /// [`Switch::process_location_holds`] skips locking `settled_waiters` and reading the clock
    /// when nothing is held and no settle was recorded.
    has_settled_waiters: AtomicBool,
    /// Earliest hold deadline currently in `state.hold_queue` (`NO_HOLD_DEADLINE_MS` when empty),
    /// kept in sync under `state` so [`Switch::run`] and [`Switch::process_location_holds`] see
    /// an empty hold queue with an atomic load and zero lock acquisitions.
    earliest_hold_deadline_ms: AtomicU64,
    poll: Mutex<Poll>,
    registry: Registry,
    waker: Waker,
    stop: AtomicBool,
    tunnel_polled: bool,
    tunnel_tx: Mutex<TunnelTxRun>,
    tunnel_rx_buf: Mutex<Vec<u8>>,
}

impl Switch {
    /// Construct a new [`Switch`] wired to the given tunnel transport, location lookup,
    /// alias directory, upstream DNS resolver, and monotonic clock.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: SwitchConfig,
        transport: Arc<dyn TunnelTransport>,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
    ) -> Result<Self, SwitchError> {
        config
            .address_config
            .validate()
            .map_err(SwitchError::InvalidConfig)?;
        config.validate_tunnel_addr(transport.local_addr())?;
        let ttl = config.location_cache_ttl_ms;
        let hold_limits = HoldLimits {
            hold_ms: config.location_hold_ms,
            max_frames_per_sandbox: config.location_hold_frames_per_sandbox,
            max_bytes_per_sandbox: config.location_hold_bytes_per_sandbox,
            max_frames_total: config.location_hold_frames_total,
            max_bytes_total: config.location_hold_bytes_total,
        };
        let nonce_gen = NonceGenerator::new();
        let poll = Poll::new().map_err(SwitchError::Io)?;
        let registry = poll.registry().try_clone().map_err(SwitchError::Io)?;
        let waker = Waker::new(&registry, WAKER_TOKEN).map_err(SwitchError::Io)?;
        let tunnel_fd = transport.recv_fd();
        if let Some(fd) = tunnel_fd {
            registry
                .register(&mut SourceFd(&fd), TUNNEL_TOKEN, Interest::READABLE)
                .map_err(SwitchError::Io)?;
        }
        Ok(Self {
            config,
            transport,
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            egress_uplink: OnceLock::new(),
            nonce_gen,
            state: Mutex::new(SwitchState {
                sandboxes: HashMap::new(),
                next_registration_gen: 0,
                moving_out: HashMap::new(),
                pending_move_in: HashMap::new(),
                location_cache: LocationCache::new(ttl),
                hold_queue: HoldQueue::new(hold_limits),
                edge_ingress_peers: EdgeIngressPeers::default(),
                stats: SwitchStats::default(),
                next_token: FIRST_SANDBOX_TOKEN,
                tokens: HashMap::new(),
                kicked: HashSet::new(),
                polled: HashSet::new(),
            }),
            settled_waiters: Mutex::new(SettledWaiters::default()),
            has_settled_waiters: AtomicBool::new(false),
            earliest_hold_deadline_ms: AtomicU64::new(NO_HOLD_DEADLINE_MS),
            poll: Mutex::new(poll),
            registry,
            waker,
            stop: AtomicBool::new(false),
            tunnel_polled: tunnel_fd.is_none(),
            tunnel_tx: Mutex::new(TunnelTxRun::default()),
            tunnel_rx_buf: Mutex::new(vec![0u8; 65_536]),
        })
    }

    /// Send internet-bound packets to `uplink` from now on, instead of tunnelling them to an
    /// edge. Set once, before sandboxes send.
    pub fn set_egress_uplink(&self, uplink: Arc<dyn EgressUplink>) -> Result<(), SwitchError> {
        self.egress_uplink
            .set(uplink)
            .map_err(|_| SwitchError::InvalidConfig("egress uplink already set"))
    }

    /// Deliver a frame an [`EgressUplink`] produced to `job_id`'s NIC, under the same lease
    /// fence and receive rate limit as tunnelled traffic. See [`EgressReturn::deliver`].
    pub fn deliver_egress_return(&self, job_id: JobId, frame: NicFrame) -> Result<(), ReturnError> {
        let now = self.clock.now_ms();
        let bytes = frame.payload.len() as u64;
        let mut st = self.state.lock().unwrap();
        let Some(sb) = st.sandboxes.get_mut(&job_id) else {
            st.stats.egress_return_drops += 1;
            return Err(ReturnError::Gone);
        };
        if now >= sb.lease_deadline_ms {
            st.stats.lease_fenced_drops += 1;
            return Err(ReturnError::Gone);
        }
        if !sb.rx_limiter.allow(bytes, 1, now) {
            st.stats.rate_limited_drops += 1;
            return Ok(());
        }
        if sb.nic.rx_enqueue_batch(std::slice::from_ref(&frame)) == 0 {
            sb.rx_limiter.refund(bytes, 1);
            return Err(ReturnError::Full(frame));
        }
        st.stats.egress_return_frames += 1;
        Ok(())
    }

    /// Called with the state lock held, as is [`EgressUplink::send`], so an uplink never sees a
    /// frame for a sandbox after its removal.
    fn uplink_sandbox_removed(&self, job_id: JobId) {
        if let Some(uplink) = self.egress_uplink.get() {
            uplink.sandbox_removed(job_id);
        }
    }

    /// Local bound UDP tunnel address of this switch.
    pub fn local_tunnel_addr(&self) -> SocketAddr {
        self.transport.local_addr()
    }

    /// Worker ID of this switch.
    pub const fn worker_id(&self) -> WorkerId {
        self.config.worker_id
    }

    /// Region ID of this switch.
    pub const fn region_id(&self) -> u16 {
        self.config.region_id
    }

    /// Addressing configuration of this switch.
    pub const fn address_config(&self) -> &AddressConfig {
        &self.config.address_config
    }

    /// Return a point-in-time snapshot of dataplane statistics.
    pub fn stats(&self) -> SwitchStats {
        self.state.lock().unwrap().stats
    }

    /// Number of currently registered local sandboxes.
    pub fn registered_sandbox_count(&self) -> usize {
        self.state.lock().unwrap().sandboxes.len()
    }

    /// Number of edge-ingress peer entries currently remembered (bounded by [`MAX_EDGE_INGRESS_PEERS`]).
    pub fn edge_ingress_peer_count(&self) -> usize {
        self.state.lock().unwrap().edge_ingress_peers.len()
    }

    /// Number of frames currently held in the location hold queue awaiting a pending fetch.
    pub fn held_location_frame_count(&self) -> usize {
        self.state.lock().unwrap().hold_queue.len()
    }

    /// Number of distinct wait keys (locations and aliases) currently recorded in the
    /// pending-settle set awaiting the next dataplane pass (bounded by
    /// `max(location_hold_frames_total, 1024)`).
    pub fn settled_location_count(&self) -> usize {
        self.settled_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys
            .len()
    }

    #[inline]
    fn settled_locations_cap(&self) -> usize {
        self.config
            .location_hold_frames_total
            .max(MIN_SETTLED_LOCATIONS_CAP)
    }

    fn record_settled_waiter(&self, key: HoldKey) {
        if self.stop.load(Ordering::Acquire) {
            return;
        }
        let cap = self.settled_locations_cap();
        let should_wake = {
            let mut settled = self
                .settled_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            if settled.overflowed || settled.keys.contains(&key) {
                false
            } else if settled.keys.len() >= cap {
                settled.overflowed = true;
                self.has_settled_waiters.store(true, Ordering::Release);
                true
            } else {
                settled.keys.insert(key);
                self.has_settled_waiters.store(true, Ordering::Release);
                true
            }
        };
        if should_wake {
            let _ = self.waker.wake();
        }
    }

    /// Notify the switch that a background location fetch for `job_id` has settled (present,
    /// absent, failed, or invalidated).
    ///
    /// Callable from any thread and never acquires the switch's dataplane state lock: records
    /// `job_id` under a dedicated leaf mutex and wakes [`Switch::run`] via the existing [`Waker`].
    ///
    /// Records IDs even when nothing is currently held (closing the settle-before-hold race
    /// between `lookup_or_pending` returning `Pending` and the frame entering `HoldQueue`). The
    /// set holds at most `max(location_hold_frames_total, 1024)` keys; when an insert would exceed
    /// that cap, an overflow flag is set instead and further inserts are skipped until the next
    /// drain, which then re-checks every key currently holding frames in `HoldQueue`.
    /// That fallback is sound because a settle notification only tells the dataplane to look
    /// again, and looking again at a key that has not settled simply holds the item again under
    /// its original deadline.
    ///
    /// Does nothing once [`Self::stop`] has been called or the switch has been retired by
    /// `retire_for_upgrade_commit` (both set `self.stop`).
    pub fn on_location_settled(&self, job_id: JobId) {
        self.record_settled_waiter(HoldKey::Location(job_id));
    }

    /// Notify the switch that a background alias fetch for `(network_id, alias)` has settled
    /// (present, absent, failed, or invalidated).
    ///
    /// Normalizes `alias` (strips a single trailing `.` and ASCII-lowercases); invalid or empty
    /// aliases are ignored without waking the dataplane. Callable from any thread and never
    /// acquires the switch's dataplane state lock.
    pub fn on_alias_settled(&self, network_id: u64, alias: &str) {
        let normalized = alias
            .strip_suffix('.')
            .unwrap_or(alias)
            .to_ascii_lowercase();
        if normalized.is_empty()
            || normalized.len() > 63
            || normalized.contains('.')
            || !normalized.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return;
        }
        self.record_settled_waiter(HoldKey::Alias {
            network_id,
            alias: normalized,
        });
    }

    #[inline]
    fn sync_earliest_hold_deadline(&self, st: &SwitchState) {
        self.earliest_hold_deadline_ms.store(
            st.hold_queue
                .earliest_deadline_ms()
                .unwrap_or(NO_HOLD_DEADLINE_MS),
            Ordering::Release,
        );
    }

    /// Return `(job_id, egress_blocks)` for every currently registered local sandbox,
    /// sorted deterministically by `job_id`.
    ///
    /// Used by `rvisor-worker` after a live-upgrade switch commit to reconstruct its
    /// attached-sandbox tracking and remaining egress port-block pool.
    pub fn attached_sandbox_metadata(&self) -> Vec<(JobId, Vec<EgressBlock>)> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<(JobId, Vec<EgressBlock>)> = st
            .sandboxes
            .values()
            .map(|sb| (sb.job_id, sb.egress_blocks.clone()))
            .collect();
        out.sort_by_key(|(id, _)| (id.shard, id.sequence));
        out
    }

    /// Return the currently cached location entry for `job_id`, if fresh.
    pub fn cached_location(&self, job_id: JobId) -> Option<LocationEntry> {
        let now = self.clock.now_ms();
        self.state.lock().unwrap().location_cache.get(job_id, now)
    }

    // ------------------------------------------------------------------------
    // Worker-Authoritative Registration & Lifecycle
    // ------------------------------------------------------------------------

    /// Register a sandbox on this switch (called ONLY by `rvisor-worker`).
    ///
    /// Performs zero host netns/veth setup and returns the sandbox's deterministic
    /// bijective IPv6 address in O(1) time. For a sealed token from another worker,
    /// allowance validity starts at registration on this clock. Time in transit is uncharged.
    pub fn register_sandbox(&self, reg: SandboxRegistration) -> Result<Ipv6Addr, SwitchError> {
        if (reg.network_id & MESH_ID_BIT) != 0 {
            return Err(SwitchError::InvalidConfig(
                "home network_id must not have MESH_ID_BIT set",
            ));
        }
        let now = self.clock.now_ms();
        let ipv6 = self.config.address_config.sandbox_ipv6(reg.job_id);

        let restored = match reg.imported_state {
            Some(ImportedSandboxState::SealedToken(token)) => Some(
                reg.egress_policy
                    .unseal_state(
                        &token,
                        reg.job_id,
                        reg.network_id,
                        &self.config.policy_token_key,
                        now,
                    )
                    .map_err(SwitchError::InvalidStateToken)?,
            ),
            Some(ImportedSandboxState::WorkerHeld(state)) => {
                if state.job_id != reg.job_id || state.network_id != reg.network_id {
                    return Err(SwitchError::InvalidStateToken(
                        StateTokenError::IdentityMismatch,
                    ));
                }
                if state.policy_digest != reg.egress_policy.digest() {
                    return Err(SwitchError::InvalidStateToken(
                        StateTokenError::PolicyMismatch,
                    ));
                }
                Some(state)
            }
            None => None,
        };

        let mut policy_engine = SandboxPolicyEngine::new(reg.egress_policy);
        if let Some(s) = restored {
            policy_engine.import_state(s, now);
        }

        let sb = LocalSandbox {
            migration_source: None,
            job_id: reg.job_id,
            registration_gen: 0,
            tenant_id: reg.tenant_id,
            environment_id: 0,
            network_id: reg.network_id,
            mesh_ids: MeshSet::EMPTY,
            mesh_names: MeshNames::EMPTY,
            epoch: reg.epoch,
            ipv6,
            lease_deadline_ms: reg.lease_deadline_ms,
            lease_expired_notified: false,
            egress_blocks: reg.egress_blocks,
            dedicated_ingress_ips: reg.dedicated_ingress_ips,
            policy_engine,
            tx_limiter: SandboxRateLimiter::new(reg.rate_limits, now),
            rx_limiter: SandboxRateLimiter::new(reg.rate_limits, now),
            gro: GroTable::default(),
            tcp_dns: TcpDnsTable::new(),
            nic: reg.nic,
            token: None,
            scheduled: false,
        };

        let mut st = self.state.lock().unwrap();
        if st.sandboxes.contains_key(&reg.job_id) {
            return Err(SwitchError::SandboxAlreadyRegistered(reg.job_id));
        }
        if st.pending_move_in.contains_key(&reg.job_id) {
            return Err(SwitchError::MoveInMismatch(
                "sandbox has a prepared move-in; attach it with attach_moved_sandbox",
            ));
        }
        let token = self.register_tx_wake_fd(&mut st, sb.nic.as_ref())?;
        self.insert_sandbox(st, sb, token, None);
        Ok(ipv6)
    }

    /// Atomically replace a registered sandbox's environment scope, private mesh memberships,
    /// and optional DNS-label membership names.
    ///
    /// Accepts either a bare [`MeshSet`] (unnamed memberships) or a [`MeshMemberships`] carrying
    /// ids and optional DNS labels. Label syntax, uniqueness, and length bounds are validated
    /// before mutating any state; on error the sandbox's previous memberships and names are
    /// untouched.
    ///
    /// Membership changes are enforced on the next frame this switch processes; frames already
    /// accepted are delivered. This switch's destination check and its own DNS answers change at
    /// once. Another switch's source check and DNS answers follow within its location TTL of its
    /// last directory lookup or `Moved` notice for the sandbox, and until then its frames are
    /// dropped here.
    pub fn set_mesh_memberships(
        &self,
        job_id: JobId,
        environment_id: u32,
        meshes: impl Into<MeshMemberships>,
    ) -> Result<(), SwitchError> {
        let meshes = meshes.into();
        let validated_names = MeshNames::validate_for(meshes.ids, &meshes.names)
            .map_err(SwitchError::InvalidConfig)?;
        let mut st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get_mut(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        sb.environment_id = environment_id;
        sb.mesh_ids = meshes.ids;
        sb.mesh_names = validated_names;
        Ok(())
    }

    /// Read a registered sandbox's current environment scope.
    pub fn environment_id(&self, job_id: JobId) -> Option<u32> {
        self.state
            .lock()
            .unwrap()
            .sandboxes
            .get(&job_id)
            .map(|sb| sb.environment_id)
    }

    /// Read a registered sandbox's current private mesh memberships.
    pub fn mesh_memberships(&self, job_id: JobId) -> Option<MeshSet> {
        self.state
            .lock()
            .unwrap()
            .sandboxes
            .get(&job_id)
            .map(|sb| sb.mesh_ids)
    }

    /// Read a registered sandbox's current private mesh membership names, positionally aligned
    /// with [`Self::mesh_memberships`].
    pub fn mesh_membership_names(&self, job_id: JobId) -> Option<Vec<Option<String>>> {
        self.state
            .lock()
            .unwrap()
            .sandboxes
            .get(&job_id)
            .map(|sb| sb.mesh_names.as_slice(sb.mesh_ids.len()).to_vec())
    }

    fn register_tx_wake_fd(
        &self,
        st: &mut SwitchState,
        nic: &dyn NicPort,
    ) -> Result<Option<Token>, SwitchError> {
        let Some(fd) = nic.tx_wake_fd() else {
            return Ok(None);
        };
        let token = Token(st.next_token);
        self.registry
            .register(&mut SourceFd(&fd), token, Interest::READABLE)
            .map_err(SwitchError::Io)?;
        st.next_token = st.next_token.wrapping_add(1);
        Ok(Some(token))
    }

    /// Insert `sb`, record its registered TX wake token, and mark its `job_id` as settled so
    /// any frames already held for it are delivered via the local path on the next pass.
    fn insert_sandbox(
        &self,
        mut st: std::sync::MutexGuard<'_, SwitchState>,
        mut sb: LocalSandbox,
        token: Option<Token>,
        authorized_source: Option<SocketAddr>,
    ) {
        let id = sb.job_id;
        sb.token = token;
        if let Some(token) = token {
            st.tokens.insert(token, id);
            st.kicked.insert(id);
        } else {
            st.polled.insert(id);
        }
        st.next_registration_gen = st.next_registration_gen.wrapping_add(1);
        if st.next_registration_gen == 0 {
            st.next_registration_gen = 1;
        }
        sb.registration_gen = st.next_registration_gen;
        sb.migration_source = authorized_source.map(|source| {
            let until = self
                .clock
                .now_ms()
                .saturating_add(self.config.straggler_grace_ms);
            (source, until)
        });
        st.moving_out.remove(&id);
        st.sandboxes.insert(id, sb);
        drop(st);
        self.on_location_settled(id);
        let _ = self.waker.wake();
    }

    fn remove_sandbox(&self, st: &mut SwitchState, id: JobId) -> Option<LocalSandbox> {
        let sb = st.sandboxes.remove(&id)?;
        let dropped_holds = st.hold_queue.remove_all_for_source(id);
        if dropped_holds > 0 {
            st.stats.location_hold_unregister_drops += dropped_holds as u64;
            self.sync_earliest_hold_deadline(st);
        }
        self.uplink_sandbox_removed(id);
        if let Some(token) = sb.token {
            st.tokens.remove(&token);
            if let Some(fd) = sb.nic.tx_wake_fd() {
                let _ = self.registry.deregister(&mut SourceFd(&fd));
            }
        }
        st.kicked.remove(&id);
        st.polled.remove(&id);
        Some(sb)
    }

    /// Mesh memberships of a sandbox the standby import has just registered, as decoded
    /// and validated from the commit.
    pub(crate) fn set_imported_mesh_memberships(
        &self,
        job_id: JobId,
        environment_id: u32,
        mesh_ids: MeshSet,
        mesh_names: MeshNames,
    ) {
        if let Some(sb) = self.state.lock().unwrap().sandboxes.get_mut(&job_id) {
            sb.environment_id = environment_id;
            sb.mesh_ids = mesh_ids;
            sb.mesh_names = mesh_names;
        }
    }

    /// Unregister a sandbox from this switch, returning its exported learned state.
    pub fn unregister_sandbox(&self, job_id: JobId) -> Option<ExportedSandboxState> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = self.remove_sandbox(&mut st, job_id)?;
        drop(st);
        Some(
            sb.policy_engine
                .export_state(sb.job_id, sb.tenant_id, sb.network_id, now),
        )
    }

    /// Unregister a sandbox from this switch, close its [`crate::SharedMemNicPort`] if backed by
    /// shared memory (marking the ring `STATE_CLOSED`), and return its exported learned state.
    ///
    /// Used by `rvisor-worker` on `detach()` so both locally attached sandboxes and sandboxes
    /// inherited across a live-upgrade switch commit close their rings uniformly.
    pub fn close_and_unregister_sandbox(&self, job_id: JobId) -> Option<ExportedSandboxState> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = self.remove_sandbox(&mut st, job_id)?;
        drop(st);
        if let Some(shm) = sb.nic.as_shm_nic() {
            shm.close();
        }
        Some(
            sb.policy_engine
                .export_state(sb.job_id, sb.tenant_id, sb.network_id, now),
        )
    }

    /// Update a sandbox's monotonic lease deadline (called by `rvisor-worker` on lease renewal).
    pub fn update_lease_deadline(
        &self,
        job_id: JobId,
        new_deadline_ms: u64,
    ) -> Result<(), SwitchError> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get_mut(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        sb.lease_deadline_ms = new_deadline_ms;
        if now >= new_deadline_ms {
            if !sb.lease_expired_notified {
                sb.lease_expired_notified = true;
                self.uplink_sandbox_removed(job_id);
            }
        } else {
            sb.lease_expired_notified = false;
            if new_deadline_ms < u64::MAX && self.egress_uplink.get().is_some() {
                let _ = self.waker.wake();
            }
        }
        Ok(())
    }

    /// Notify the attached [`EgressUplink`] about any sandbox whose lease has expired, and return
    /// how long until the earliest remaining finite lease expires.
    fn notify_expired_leases(&self, st: &mut SwitchState, now: u64) -> Option<Duration> {
        let uplink = self.egress_uplink.get()?;
        let mut earliest: Option<u64> = None;
        for sb in st.sandboxes.values_mut() {
            if sb.lease_deadline_ms == u64::MAX {
                continue;
            }
            if now >= sb.lease_deadline_ms {
                if !sb.lease_expired_notified {
                    sb.lease_expired_notified = true;
                    uplink.sandbox_removed(sb.job_id);
                }
            } else {
                earliest =
                    Some(earliest.map_or(sb.lease_deadline_ms, |e| e.min(sb.lease_deadline_ms)));
            }
        }
        earliest.map(|d| Duration::from_millis(d.saturating_sub(now)))
    }

    /// Export a sandbox's learned DNS allowances and remembered flow verdicts.
    pub fn export_sandbox_state(&self, job_id: JobId) -> Result<ExportedSandboxState, SwitchError> {
        self.export_sandbox_state_at(job_id, self.clock.now_ms())
    }

    fn export_sandbox_state_at(
        &self,
        job_id: JobId,
        now: u64,
    ) -> Result<ExportedSandboxState, SwitchError> {
        let st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        Ok(sb
            .policy_engine
            .export_state(sb.job_id, sb.tenant_id, sb.network_id, now))
    }

    /// Export and seal a sandbox's learned state into an HMAC-SHA256 authenticated opaque token.
    pub fn export_sealed_sandbox_state(&self, job_id: JobId) -> Result<Vec<u8>, SwitchError> {
        let now = self.clock.now_ms();
        let state = self.export_sandbox_state_at(job_id, now)?;
        Ok(seal_sandbox_state(
            &state,
            &self.config.policy_token_key,
            now,
        ))
    }

    /// Import worker-held exported state into an already registered sandbox.
    pub fn import_sandbox_state(
        &self,
        job_id: JobId,
        state: ExportedSandboxState,
    ) -> Result<(), SwitchError> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get_mut(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        if state.job_id != sb.job_id || state.network_id != sb.network_id {
            return Err(SwitchError::InvalidStateToken(
                StateTokenError::IdentityMismatch,
            ));
        }
        if state.policy_digest != sb.policy_engine.policy.digest() {
            return Err(SwitchError::InvalidStateToken(
                StateTokenError::PolicyMismatch,
            ));
        }
        sb.policy_engine.import_state(state, now);
        Ok(())
    }

    /// Verify and import an HMAC-SHA256 sealed policy state token into a registered sandbox.
    pub fn import_sealed_sandbox_state(
        &self,
        job_id: JobId,
        token: &[u8],
    ) -> Result<(), SwitchError> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let sb = st
            .sandboxes
            .get_mut(&job_id)
            .ok_or(SwitchError::SandboxNotFound(job_id))?;
        let unsealed = unseal_sandbox_state(
            token,
            sb.job_id,
            sb.network_id,
            &sb.policy_engine.policy.digest(),
            &self.config.policy_token_key,
            now,
        )
        .map_err(SwitchError::InvalidStateToken)?;
        sb.policy_engine.import_state(unsealed, now);
        Ok(())
    }

    /// Evict all cached location entries for a departed worker immediately.
    pub fn on_worker_departed(&self, worker_id: WorkerId) -> usize {
        self.state
            .lock()
            .unwrap()
            .location_cache
            .on_worker_departed(worker_id)
    }

    // ------------------------------------------------------------------------
    // Live Migration Cutover (Package L4)
    // ------------------------------------------------------------------------

    /// Source-side live-migration cutover:
    ///
    /// 1. Drains unconsumed RX frames from `rx_consumer_idx` onward (never re-sending
    ///    frames `< rx_consumer_idx` that the freezing source warden already processed).
    /// 2. Forwards drained frames over the tunnel to `target_addr` stamped with `new_epoch`.
    /// 3. Exports switch-learned DNS allowances & flow verdicts (plus sealed HMAC token).
    /// 4. Installs a bounded straggler-forwarding entry for `straggler_grace_ms` so late
    ///    packets are forwarded to `target_addr` and trigger `Moved` replies to peers/edges.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_move_out(
        &self,
        job_id: JobId,
        rx_consumer_idx: u64,
        target_worker_id: WorkerId,
        target_addr: SocketAddr,
        target_region_id: u16,
        new_epoch: PlacementEpoch,
    ) -> Result<MoveOutSummary, SwitchError> {
        let now = self.clock.now_ms();

        // Remove sandbox and extract its unconsumed RX frames + policy state under lock.
        let (drained, exported_state, network_id, sandbox_ipv6) = {
            let mut st = self.state.lock().unwrap();
            let current_epoch = st
                .sandboxes
                .get(&job_id)
                .ok_or(SwitchError::SandboxNotFound(job_id))?
                .epoch;
            if new_epoch <= current_epoch {
                return Err(SwitchError::StaleEpoch {
                    current: current_epoch,
                    requested: new_epoch,
                });
            }

            let mut sb = self.remove_sandbox(&mut st, job_id).unwrap();

            // Flush any pending GRO buckets into the RX ring first so they receive
            // sequence numbers >= rx_consumer_idx and are not lost.
            let mut gro_flushed = Vec::new();
            sb.gro.flush_all(&mut gro_flushed);
            if !gro_flushed.is_empty() {
                sb.nic.rx_enqueue_batch(&gro_flushed);
            }

            let drained = sb.nic.drain_rx_from(rx_consumer_idx);
            let exported =
                sb.policy_engine
                    .export_state(sb.job_id, sb.tenant_id, sb.network_id, now);
            let tenant_id = sb.tenant_id;
            let environment_id = sb.environment_id;
            let net_id = sb.network_id;
            let mesh_ids = sb.mesh_ids;

            st.moving_out.insert(
                job_id,
                MovingOutEntry {
                    migration_source: sb.migration_source,
                    tenant_id,
                    environment_id,
                    network_id: net_id,
                    mesh_ids,
                    target_worker_id,
                    target_addr,
                    target_region_id,
                    new_epoch,
                    grace_until_ms: now.saturating_add(self.config.straggler_grace_ms),
                },
            );
            st.location_cache.upsert(
                LocationEntry {
                    job_id,
                    worker_id: target_worker_id,
                    worker_addr: target_addr,
                    region_id: target_region_id,
                    epoch: new_epoch,
                    tenant_id,
                    environment_id,
                    network_id: net_id,
                    mesh_ids,
                },
                now,
            );
            st.stats.move_out_drained_frames += drained.len() as u64;

            (drained, exported, net_id, sb.ipv6)
        };

        // Forward all drained frames to target switch stamped with `new_epoch`.
        for frame in &drained {
            let mut tunnel_flags = TunnelFlags::NONE;
            if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
                tunnel_flags = TunnelFlags::CONTROL_ENDPOINT;
            } else if frame
                .header
                .flags
                .contains(NicFrameFlags::DEDICATED_INGRESS)
            {
                tunnel_flags = TunnelFlags::DEDICATED_INGRESS;
            } else if let Some(ip) = frame.payload.first_chunk::<40>()
                && ip[0] >> 4 == 6
                && ip[8..14] == self.config.address_config.edge_ingress_prefix
                && ip[24..40] == sandbox_ipv6.octets()
            {
                tunnel_flags = TunnelFlags::EDGE_INGRESS;
            }

            let segments = if frame.header.flags.is_gso() || frame.header.gso_mss > 0 {
                segment_tcp_gso(frame)
            } else {
                vec![frame.payload.clone()]
            };

            for seg in segments {
                if let Err(e) = self.send_tunnel_packet(
                    target_addr,
                    TunnelMessageType::Data,
                    tunnel_flags,
                    network_id,
                    job_id,
                    target_region_id,
                    new_epoch,
                    &seg,
                ) {
                    self.flush_tunnel_tx();
                    return Err(e);
                }
            }
        }
        self.flush_tunnel_tx();

        let sealed_state_token =
            seal_sandbox_state(&exported_state, &self.config.policy_token_key, now);

        Ok(MoveOutSummary {
            drained_frames: drained.len(),
            exported_state,
            sealed_state_token,
        })
    }

    /// Target-side cutover preparation: starts buffering inbound frames for
    /// `(job_id, expected_epoch)` before the target warden attaches, preserving
    /// the sandbox's `environment_id`, `mesh_ids`, and optional DNS-label membership
    /// names so inbound mesh frames are validated and buffered and the environment
    /// and names travel across attach.
    ///
    /// Accepts either a bare [`MeshSet`] (unnamed memberships) or a [`MeshMemberships`]
    /// carrying ids and optional DNS labels. Label syntax, uniqueness, and length bounds
    /// are validated before mutating any state; on error no pending move-in entry is
    /// inserted or modified.
    pub fn prepare_move_in(
        &self,
        job_id: JobId,
        expected_epoch: PlacementEpoch,
        network_id: u64,
        environment_id: u32,
        meshes: impl Into<MeshMemberships>,
        authorized_source: Option<SocketAddr>,
    ) -> Result<(), SwitchError> {
        if (network_id & MESH_ID_BIT) != 0 {
            return Err(SwitchError::InvalidConfig(
                "home network_id must not have MESH_ID_BIT set",
            ));
        }
        let meshes = meshes.into();
        let validated_names = MeshNames::validate_for(meshes.ids, &meshes.names)
            .map_err(SwitchError::InvalidConfig)?;
        let mut st = self.state.lock().unwrap();
        if st.sandboxes.contains_key(&job_id) {
            return Err(SwitchError::SandboxAlreadyRegistered(job_id));
        }
        st.pending_move_in.insert(
            job_id,
            PendingMoveIn {
                expected_epoch,
                environment_id,
                network_id,
                mesh_ids: meshes.ids,
                mesh_names: validated_names,
                authorized_source,
                buffered: VecDeque::new(),
                cap: self.config.target_move_buffer_cap,
            },
        );
        Ok(())
    }

    /// Target-side cutover attach: registers the moved sandbox atomically and
    /// delivers all buffered frames in exact arrival order with zero double delivery.
    pub fn attach_moved_sandbox(
        &self,
        reg: SandboxRegistration,
    ) -> Result<MoveInSummary, SwitchError> {
        if (reg.network_id & MESH_ID_BIT) != 0 {
            return Err(SwitchError::InvalidConfig(
                "home network_id must not have MESH_ID_BIT set",
            ));
        }
        let job_id = reg.job_id;
        let now = self.clock.now_ms();
        let ipv6 = self.config.address_config.sandbox_ipv6(job_id);
        let policy_digest = reg.egress_policy.digest();

        // Validate imported state before mutating pending buffer.
        let restored = match reg.imported_state {
            Some(ImportedSandboxState::SealedToken(token)) => {
                let state = unseal_sandbox_state(
                    &token,
                    job_id,
                    reg.network_id,
                    &policy_digest,
                    &self.config.policy_token_key,
                    now,
                )
                .map_err(SwitchError::InvalidStateToken)?;
                Some(state)
            }
            Some(ImportedSandboxState::WorkerHeld(state)) => {
                if state.job_id != job_id || state.network_id != reg.network_id {
                    return Err(SwitchError::InvalidStateToken(
                        StateTokenError::IdentityMismatch,
                    ));
                }
                if state.policy_digest != policy_digest {
                    return Err(SwitchError::InvalidStateToken(
                        StateTokenError::PolicyMismatch,
                    ));
                }
                Some(state)
            }
            None => None,
        };

        let mut policy_engine = SandboxPolicyEngine::new(reg.egress_policy);
        if let Some(s) = restored {
            policy_engine.import_state(s, now);
        }

        let mut st = self.state.lock().unwrap();
        if st.sandboxes.contains_key(&job_id) {
            return Err(SwitchError::SandboxAlreadyRegistered(job_id));
        }
        let pending = st
            .pending_move_in
            .get(&job_id)
            .ok_or(SwitchError::MoveInNotPrepared(job_id))?;
        if pending.expected_epoch != reg.epoch {
            return Err(SwitchError::MoveInMismatch(
                "registration epoch does not match prepared move-in epoch",
            ));
        }
        if pending.network_id != reg.network_id {
            return Err(SwitchError::MoveInMismatch(
                "registration network_id does not match prepared move-in network_id",
            ));
        }

        let token = self.register_tx_wake_fd(&mut st, reg.nic.as_ref())?;
        let pending = st.pending_move_in.remove(&job_id).unwrap();
        let buffered_vec: Vec<NicFrame> = pending.buffered.into_iter().collect();

        let delivered = if now < reg.lease_deadline_ms && !buffered_vec.is_empty() {
            reg.nic.rx_enqueue_batch(&buffered_vec)
        } else {
            if now >= reg.lease_deadline_ms {
                st.stats.lease_fenced_drops += buffered_vec.len() as u64;
            }
            0
        };
        st.stats.move_in_delivered_frames += delivered as u64;

        let sb = LocalSandbox {
            migration_source: None,
            job_id,
            registration_gen: 0,
            tenant_id: reg.tenant_id,
            environment_id: pending.environment_id,
            network_id: reg.network_id,
            mesh_ids: pending.mesh_ids,
            mesh_names: pending.mesh_names,
            epoch: reg.epoch,
            ipv6,
            lease_deadline_ms: reg.lease_deadline_ms,
            lease_expired_notified: false,
            egress_blocks: reg.egress_blocks,
            dedicated_ingress_ips: reg.dedicated_ingress_ips,
            policy_engine,
            tx_limiter: SandboxRateLimiter::new(reg.rate_limits, now),
            rx_limiter: SandboxRateLimiter::new(reg.rate_limits, now),
            gro: GroTable::default(),
            tcp_dns: TcpDnsTable::new(),
            nic: reg.nic,
            token: None,
            scheduled: false,
        };
        self.insert_sandbox(st, sb, token, pending.authorized_source);

        Ok(MoveInSummary {
            sandbox_ipv6: ipv6,
            delivered_buffered_frames: delivered,
        })
    }

    // ------------------------------------------------------------------------
    // Dataplane Poll & Forwarding Loops
    // ------------------------------------------------------------------------

    /// Poll settled/expired location holds, all registered sandboxes' TX rings, AND the inbound
    /// UDP tunnel once.
    ///
    /// # Concurrency
    ///
    /// The dataplane entry points ([`Self::run`], [`Self::poll_once`], [`Self::poll_sandbox_tx`],
    /// and [`Self::poll_tunnel_rx`]) are for **one thread at a time** ([`Self::run`] serialises
    /// its own callers, but manual `poll_*` calls are not locked against each other or against
    /// [`Self::run`]). Per-destination FIFO ordering of held frames and the settle-before-hold
    /// hand-off of settled IDs rely on a single dataplane caller.
    ///
    /// Returns the total number of frames and datagrams processed.
    pub fn poll_once(&self) -> usize {
        let held = self.process_location_holds();
        let tx = self.poll_sandbox_tx();
        let rx = self.poll_tunnel_rx();
        held + tx + rx
    }

    #[inline]
    fn next_hold_wait(&self) -> Option<Duration> {
        let deadline = self.earliest_hold_deadline_ms.load(Ordering::Acquire);
        if deadline == NO_HOLD_DEADLINE_MS {
            None
        } else {
            Some(Duration::from_millis(
                deadline.saturating_sub(self.clock.now_ms()),
            ))
        }
    }

    /// Expire overdue held frames and re-process held frames whose destination location settled.
    ///
    /// When nothing is held (`earliest_hold_deadline_ms == NO_HOLD_DEADLINE_MS`) and no settle
    /// has been recorded (`!has_settled_locations`), returns immediately after atomic loads with
    /// zero lock acquisitions and zero clock reads. If `settled_locations` overflowed, re-checks
    /// every destination currently holding frames in `HoldQueue` (bounded by
    /// `location_hold_frames_total`); this is sound because a settle only tells the dataplane to
    /// look again, and an unsettled ID is simply re-held under its original deadline.
    fn process_location_holds(&self) -> usize {
        let earliest = self.earliest_hold_deadline_ms.load(Ordering::Acquire);
        let has_settled = self.has_settled_waiters.load(Ordering::Acquire);
        if earliest == NO_HOLD_DEADLINE_MS {
            if !has_settled {
                return 0;
            }
            let mut settled = self
                .settled_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _ = std::mem::take(&mut settled.keys);
            settled.overflowed = false;
            self.has_settled_waiters.store(false, Ordering::Release);
            return 0;
        }

        let now = self.clock.now_ms();
        let mut processed = 0usize;

        // 1. Expire overdue items from the front of the arrival-ordered FIFO (O(1) per expired
        // item; skipped with one atomic load when empty or front is not yet due).
        if earliest <= now {
            let mut expired_dns: Vec<HeldItem> = Vec::new();
            {
                let mut st = self.state.lock().unwrap();
                let mut any = false;
                while let Some(item) = st.hold_queue.pop_expired(now) {
                    any = true;
                    match item.payload {
                        HeldPayload::Data { .. } => {
                            st.stats.location_hold_expired_drops += 1;
                            processed += 1;
                        }
                        HeldPayload::UdpDns { .. } => {
                            expired_dns.push(item);
                        }
                    }
                }
                if any {
                    self.sync_earliest_hold_deadline(&st);
                }
            }
            for item in expired_dns {
                processed += 1;
                let HeldPayload::UdpDns {
                    dns_server_ip,
                    client_ip,
                    client_port,
                    query_offset,
                    query_len,
                } = item.payload
                else {
                    unreachable!();
                };
                self.handle_udp_dns_query(
                    item.src_id,
                    item.src_gen,
                    dns_server_ip,
                    client_ip,
                    client_port,
                    query_offset,
                    query_len,
                    item.frame,
                    now,
                    Some(HeldUdpDns::Expired),
                );
            }
        }

        // 2. Drain settled wait keys (replacing the table via `std::mem::take` so a transient
        // burst never leaves a large allocation behind) and re-process their held items in
        // arrival order.
        if has_settled {
            let (settled_keys, overflowed) = {
                let mut settled = self
                    .settled_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let keys = std::mem::take(&mut settled.keys);
                let overflowed = std::mem::replace(&mut settled.overflowed, false);
                self.has_settled_waiters.store(false, Ordering::Release);
                (keys, overflowed)
            };

            if (overflowed || !settled_keys.is_empty())
                && self.earliest_hold_deadline_ms.load(Ordering::Acquire) != NO_HOLD_DEADLINE_MS
            {
                if overflowed {
                    let waiting = self.state.lock().unwrap().hold_queue.waiting_destinations();
                    for wait_key in &waiting {
                        processed += self.process_settled_dst(wait_key, now);
                    }
                } else {
                    for wait_key in &settled_keys {
                        processed += self.process_settled_dst(wait_key, now);
                    }
                }
            }
        }

        if processed > 0 {
            self.flush_tunnel_tx();
        }
        processed
    }

    fn process_settled_dst(&self, wait_key: &HoldKey, now: u64) -> usize {
        let mut processed = 0usize;
        loop {
            let checked_out = {
                let mut st = self.state.lock().unwrap();
                if st.hold_queue.is_empty() {
                    break;
                }
                st.hold_queue.checkout_next_for_dst(wait_key)
            };
            let Some((idx, item)) = checked_out else {
                break;
            };
            let guard = CheckedOutHoldGuard::new(self, idx);
            processed += 1;
            let reheld_same_dst = match item.payload {
                HeldPayload::Data { dst_id } => self.forward_sandbox_to_sandbox(
                    item.src_id,
                    item.src_gen,
                    dst_id,
                    item.frame,
                    now,
                    Some((guard, item.deadline_ms)),
                ),
                HeldPayload::UdpDns {
                    dns_server_ip,
                    client_ip,
                    client_port,
                    query_offset,
                    query_len,
                } => self.handle_udp_dns_query(
                    item.src_id,
                    item.src_gen,
                    dns_server_ip,
                    client_ip,
                    client_port,
                    query_offset,
                    query_len,
                    item.frame,
                    now,
                    Some(HeldUdpDns::Settled {
                        guard,
                        waiting_on: wait_key.clone(),
                        deadline_ms: item.deadline_ms,
                    }),
                ),
            };
            if reheld_same_dst {
                // `wait_key` is still pending and the head item was restored to the front of
                // `by_dst[wait_key]`; stop draining this key so later frames never leapfrog ahead of
                // it if the fetch completes mid-pass.
                break;
            }
        }
        processed
    }

    /// Run the dataplane until [`Self::stop`], blocking in `epoll` while there is no work.
    ///
    /// One epoll set holds every sandbox's TX ring wake fd, the tunnel socket, and a waker for
    /// registration changes, settled locations, and stop. Ports or transports without a wake fd
    /// are polled every [`POLLED_PORT_INTERVAL`] while idle, and [`SwitchConfig::idle_spin`] keeps
    /// it polling for a while after the last frame. The switch has no timers of its own: lease
    /// fences, TTLs, hold deadlines, and straggler grace are checked against the clock on the
    /// dataplane pass, with `epoll` waking no later than the earliest lease or hold deadline.
    ///
    /// # Concurrency
    ///
    /// The dataplane entry points ([`Self::run`], [`Self::poll_once`], [`Self::poll_sandbox_tx`],
    /// and [`Self::poll_tunnel_rx`]) are for **one thread at a time**. Concurrent callers of
    /// [`Self::run`] serialise on `self.poll`, and after [`Self::stop`] it returns immediately;
    /// callers must not invoke [`Self::poll_once`], [`Self::poll_sandbox_tx`], or
    /// [`Self::poll_tunnel_rx`] concurrently with [`Self::run`]. Per-destination FIFO ordering of
    /// held frames and the settle-before-hold hand-off of settled IDs rely on a single dataplane
    /// caller.
    pub fn run(&self) {
        let mut poll = self.poll.lock().unwrap_or_else(|e| e.into_inner());
        let mut events = Events::with_capacity(256);
        let mut ready: Vec<JobId> = Vec::new();
        let mut woken: Vec<Token> = Vec::new();
        let mut tunnel_ready = true;
        let idle_spin = self.config.idle_spin;
        let mut has_polled = true;
        let mut polled_full = false;
        let mut spin_until: Option<Instant> = None;
        let mut next_lease_wait: Option<Duration> = None;
        let mut next_hold_wait: Option<Duration> = self.next_hold_wait();

        while !self.stop.load(Ordering::Acquire) {
            let idle = ready.is_empty()
                && !tunnel_ready
                && !polled_full
                && !spin_until.is_some_and(|t| Instant::now() < t);
            let timeout = if !idle {
                Some(Duration::ZERO)
            } else {
                let base = has_polled.then_some(POLLED_PORT_INTERVAL);
                [base, next_lease_wait, next_hold_wait]
                    .into_iter()
                    .flatten()
                    .min()
            };
            if let Err(e) = poll.poll(&mut events, timeout)
                && e.kind() != std::io::ErrorKind::Interrupted
            {
                return;
            }
            woken.clear();
            for ev in &events {
                match ev.token() {
                    WAKER_TOKEN => {}
                    TUNNEL_TOKEN => tunnel_ready = true,
                    t => woken.push(t),
                }
            }
            {
                let mut guard = self.state.lock().unwrap();
                let st = &mut *guard;
                st.stats.loop_passes += 1;
                for id in std::mem::take(&mut st.kicked) {
                    schedule(st, id, &mut ready);
                }
                for t in &woken {
                    if let Some(&id) = st.tokens.get(t)
                        && let Some(sb) = st.sandboxes.get(&id)
                    {
                        sb.nic.disarm_tx_wakeup();
                        schedule(st, id, &mut ready);
                    }
                }
                has_polled = self.tunnel_polled || !st.polled.is_empty();
                next_lease_wait = self.notify_expired_leases(st, self.clock.now_ms());
            }
            let mut work = self.process_location_holds();
            let (tx_work, full) = self.service_tx(&mut ready);
            work += tx_work;
            polled_full = full;
            if tunnel_ready || self.tunnel_polled {
                let (rx, drained) = self.drain_tunnel_rx();
                tunnel_ready = !drained;
                work += rx;
            }
            next_hold_wait = self.next_hold_wait();
            if work > 0 && !idle_spin.is_zero() {
                spin_until = Some(Instant::now() + idle_spin);
            }
        }
    }

    /// Make [`Self::run`] return.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.waker.wake();
    }

    /// Drain one TX batch from each ready sandbox and each polled port, arming every ring that
    /// comes up empty. Rings still holding frames stay on `ready`. Also returns whether a polled
    /// port filled its batch, i.e. may hold more.
    fn service_tx(&self, ready: &mut Vec<JobId>) -> (usize, bool) {
        let now = self.clock.now_ms();
        let max = self.config.tx_batch_size.max(1);
        let mut drained = Vec::new();
        let mut polled_full = false;
        {
            let mut guard = self.state.lock().unwrap();
            let st = &mut *guard;
            st.moving_out.retain(|_, m| now < m.grace_until_ms);
            let mut fenced = 0u64;
            ready.retain(|id| {
                let Some(sb) = st.sandboxes.get_mut(id) else {
                    return false;
                };
                let n = dequeue_tx(sb, max, now, &mut fenced, &mut drained);
                sb.scheduled = n >= max || sb.nic.arm_tx_wakeup() == TxWake::Pending;
                sb.scheduled
            });
            for id in &st.polled {
                if let Some(sb) = st.sandboxes.get(id) {
                    polled_full |= dequeue_tx(sb, max, now, &mut fenced, &mut drained) >= max;
                }
            }
            st.stats.lease_fenced_drops += fenced;
        }
        (self.process_tx_batches(drained, now), polled_full)
    }

    /// Drain and process TX batches from all registered local sandboxes.
    ///
    /// # Concurrency
    ///
    /// Part of the single-caller dataplane contract shared with [`Self::run`], [`Self::poll_once`],
    /// and [`Self::poll_tunnel_rx`]: call from only one thread at a time and never concurrently
    /// with [`Self::run`]. Per-destination FIFO ordering of held frames and the settle-before-hold
    /// hand-off of settled IDs rely on a single dataplane caller.
    pub fn poll_sandbox_tx(&self) -> usize {
        let now = self.clock.now_ms();
        let tx_batch_size = self.config.tx_batch_size;

        // Drain under the switch lock with the inline lease check; process after releasing it.
        let mut drained_batches: Vec<(JobId, Vec<NicFrame>)> = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            // Garbage-collect expired straggler entries periodically.
            st.moving_out.retain(|_, m| now < m.grace_until_ms);

            let mut fenced_drops = 0u64;
            for sb in st.sandboxes.values() {
                dequeue_tx(
                    sb,
                    tx_batch_size,
                    now,
                    &mut fenced_drops,
                    &mut drained_batches,
                );
            }
            st.stats.lease_fenced_drops += fenced_drops;
            let _ = self.notify_expired_leases(&mut st, now);
        }
        self.process_tx_batches(drained_batches, now)
    }

    fn process_tx_batches(&self, drained: Vec<(JobId, Vec<NicFrame>)>, now: u64) -> usize {
        let mut processed = 0usize;
        for (src_id, batch) in drained {
            for frame in batch {
                processed += 1;
                self.process_sandbox_tx_frame(src_id, frame, now);
            }
        }
        self.flush_tunnel_tx();
        processed
    }

    fn process_sandbox_tx_frame(&self, src_id: JobId, frame: NicFrame, now: u64) {
        let is_gso = frame.header.flags.is_gso() || frame.header.gso_mss > 0;
        let Some(parsed) = parse_ip_packet_with_gso(&frame.payload, is_gso) else {
            return;
        };

        // 1. Control-endpoint prefix is NEVER reachable from any sandbox.
        if let IpAddr::V6(dst_v6) = parsed.dst_ip
            && self.config.address_config.is_control_ipv6(dst_v6)
        {
            self.state.lock().unwrap().stats.control_prefix_drops += 1;
            return;
        }

        // Check TX rate limit and grab sender metadata under lock.
        let (src_gen, src_tenant, src_network, src_ipv6) = {
            let mut st = self.state.lock().unwrap();
            let Some(sb) = st.sandboxes.get_mut(&src_id) else {
                return;
            };
            if now >= sb.lease_deadline_ms {
                st.stats.lease_fenced_drops += 1;
                return;
            }
            if !sb.tx_limiter.allow(frame.payload.len() as u64, 1, now) {
                st.stats.rate_limited_drops += 1;
                return;
            }
            (sb.registration_gen, sb.tenant_id, sb.network_id, sb.ipv6)
        };

        // 2. DNS proxy interception (UDP/53 & TCP/53 to configured switch DNS IP).
        if self.config.address_config.is_dns_proxy_ip(parsed.dst_ip) {
            match parsed.transport {
                TransportMeta::Udp {
                    src_port,
                    dst_port: 53,
                    payload_offset,
                    payload_len,
                } => {
                    self.handle_udp_dns_query(
                        src_id,
                        src_gen,
                        parsed.dst_ip,
                        parsed.src_ip,
                        src_port,
                        payload_offset,
                        payload_len,
                        frame,
                        now,
                        None,
                    );
                    return;
                }
                TransportMeta::Tcp { dst_port: 53, .. } => {
                    self.handle_tcp_dns_packet(
                        src_id,
                        src_tenant,
                        src_network,
                        &parsed,
                        &frame.payload,
                        now,
                    );
                    return;
                }
                _ => {}
            }
        }

        // 3. Internal sandbox-to-sandbox IPv6 forwarding (`private_prefix`).
        if let IpAddr::V6(dst_v6) = parsed.dst_ip
            && let Some(dst_id) = self.config.address_config.decode_sandbox_ipv6(dst_v6)
        {
            // Prevent a compromised warden from spoofing another sandbox's private IPv6 source.
            if parsed.src_ip != IpAddr::V6(src_ipv6) {
                self.state.lock().unwrap().stats.spoofed_egress_drops += 1;
                return;
            }
            self.forward_sandbox_to_sandbox(src_id, src_gen, dst_id, frame, now, None);
            return;
        }

        // 4. Edge-ingress replies (`edge_ingress_prefix`), before external egress.
        if let IpAddr::V6(dst_v6) = parsed.dst_ip
            && self.config.address_config.is_edge_ingress_ipv6(dst_v6)
        {
            self.handle_edge_ingress_reply(src_id, src_network, src_ipv6, dst_v6, &parsed, frame);
            return;
        }

        // 5. External egress (IPv4 or non-private IPv6): validate source block + policy!
        self.handle_external_egress(src_id, src_network, &parsed, frame, now);
    }

    fn quotes_edge_request(packet: &[u8], edge_ip: Ipv6Addr, sandbox_ip: Ipv6Addr) -> bool {
        // Use the wire payload length, even when the NIC frame carries trailing bytes.
        let payload_len = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
        let Some(quote) = packet.get(40 + 8..40 + payload_len) else {
            return false;
        };
        quote.len() >= 40
            && quote[0] >> 4 == 6
            && quote[8..24] == edge_ip.octets()
            && quote[24..40] == sandbox_ip.octets()
            && !(quote.len() > 40
                && quote[6] == IPPROTO_ICMPV6
                && matches!(quote[40], 0..=127 | 137))
    }

    fn handle_edge_ingress_reply(
        &self,
        src_id: JobId,
        src_network: u64,
        src_ipv6: Ipv6Addr,
        dst_v6: Ipv6Addr,
        parsed: &crate::address::ParsedIpPacket,
        frame: NicFrame,
    ) {
        if parsed.src_ip != IpAddr::V6(src_ipv6) {
            self.state.lock().unwrap().stats.spoofed_egress_drops += 1;
            return;
        }

        match parsed.transport {
            TransportMeta::Tcp { flags, .. } => {
                if (flags & tcp_flags::SYN) != 0 && (flags & tcp_flags::ACK) == 0 {
                    self.state
                        .lock()
                        .unwrap()
                        .stats
                        .edge_ingress_reply_syn_drops += 1;
                    return;
                }
            }
            TransportMeta::Icmp {
                icmp_type: 1..=4, ..
            } if parsed.proto == IPPROTO_ICMPV6
                && Self::quotes_edge_request(&frame.payload, dst_v6, src_ipv6) => {}
            _ => {
                self.state
                    .lock()
                    .unwrap()
                    .stats
                    .edge_ingress_reply_proto_drops += 1;
                return;
            }
        }

        let (peer_addr, used_fallback, sb_epoch) = {
            let mut st = self.state.lock().unwrap();
            let (peer_addr, used_fallback) = match st.edge_ingress_peers.get(dst_v6) {
                Some(addr) => (addr, false),
                None => {
                    let configured = self
                        .config
                        .edge_ingress_reply_addr
                        .or_else(|| self.config.edge_addrs.get(&self.config.region_id).copied())
                        .or(self.config.default_edge_addr)
                        .filter(|addr| self.config.authenticated_edges.contains(addr));
                    let Some(addr) = configured else {
                        st.stats.edge_ingress_reply_unknown_peer_drops += 1;
                        return;
                    };
                    (addr, true)
                }
            };
            let Some(sb_epoch) = st.sandboxes.get(&src_id).map(|sb| sb.epoch) else {
                return;
            };
            (peer_addr, used_fallback, sb_epoch)
        };

        let segments = segment_tcp_gso(&frame);
        if segments.len() > 1 {
            self.state.lock().unwrap().stats.gso_segments_emitted += segments.len() as u64;
        }
        for seg in segments {
            if self
                .send_tunnel_packet(
                    peer_addr,
                    TunnelMessageType::Data,
                    TunnelFlags::EDGE_INGRESS,
                    src_network,
                    src_id,
                    self.config.region_id,
                    sb_epoch,
                    &seg,
                )
                .is_ok()
            {
                let mut st = self.state.lock().unwrap();
                st.stats.edge_ingress_reply_forwarded += 1;
                if used_fallback {
                    st.stats.edge_ingress_reply_fallback_sends += 1;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_udp_dns_query(
        &self,
        src_id: JobId,
        src_gen: u64,
        dns_server_ip: IpAddr,
        client_ip: IpAddr,
        client_port: u16,
        query_offset: usize,
        query_len: usize,
        frame: NicFrame,
        now: u64,
        mut held: Option<HeldUdpDns<'_>>,
    ) -> bool {
        let allow_pending = match &held {
            None => self.config.location_hold_ms > 0,
            Some(HeldUdpDns::Settled { deadline_ms, .. }) => now < *deadline_ms,
            Some(HeldUdpDns::Expired) => false,
        };
        let is_settled = matches!(held, Some(HeldUdpDns::Settled { .. }));
        let is_expired = matches!(held, Some(HeldUdpDns::Expired));
        let is_held = held.is_some();

        let (tenant_id, network_id, policy, environment_id, mesh_ids, mesh_names) = {
            let mut st = self.state.lock().unwrap();
            let Some(sb) = st
                .sandboxes
                .get(&src_id)
                .filter(|sb| sb.registration_gen == src_gen)
            else {
                if let Some(h) = held.take() {
                    if let HeldUdpDns::Settled { guard, .. } = h {
                        guard.finish(&mut st);
                    }
                    st.stats.location_hold_unregister_drops += 1;
                }
                return false;
            };
            if now >= sb.lease_deadline_ms {
                if let Some(HeldUdpDns::Settled { guard, .. }) = held.take() {
                    guard.finish(&mut st);
                }
                st.stats.lease_fenced_drops += 1;
                return false;
            }
            (
                sb.tenant_id,
                sb.network_id,
                sb.policy_engine.policy.clone(),
                sb.environment_id,
                sb.mesh_ids,
                sb.mesh_names.clone(),
            )
        };

        let proxy = DnsProxy {
            address_config: &self.config.address_config,
            aliases: self.aliases.as_ref(),
            upstream: self.upstream_dns.as_ref(),
        };

        let first_pending: RefCell<Option<HoldKey>> = RefCell::new(None);
        let query_wire = &frame.payload[query_offset..query_offset + query_len];
        let outcome = proxy.handle_query_with_pending(
            query_wire,
            Some(src_id),
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
            &mesh_names,
            &policy,
            now,
            allow_pending,
            |id| {
                if allow_pending {
                    self.resolve_sandbox_network_or_pending(id, src_id, now, |pending_id| {
                        let mut slot = first_pending.borrow_mut();
                        if slot.is_none() {
                            *slot = Some(HoldKey::Location(pending_id));
                        }
                    })
                } else {
                    self.resolve_sandbox_network(id, src_id, now)
                }
            },
            |pending_net, pending_alias| {
                let mut slot = first_pending.borrow_mut();
                if slot.is_none() {
                    *slot = Some(HoldKey::Alias {
                        network_id: pending_net,
                        alias: pending_alias.to_owned(),
                    });
                }
            },
        );

        let pending_key = first_pending.into_inner();
        if allow_pending
            && !outcome.ambiguous_alias
            && let Some(wait_key) = pending_key
        {
            // Discard this pass's outcome (internal-name queries have no side effects in DnsProxy)
            // and hold (or re-hold) the query waiting on the first pending alias or location key.
            let mut st = self.state.lock().unwrap();
            let same_sb = st
                .sandboxes
                .get(&src_id)
                .is_some_and(|sb| sb.registration_gen == src_gen);
            if !same_sb {
                if let Some(HeldUdpDns::Settled { guard, .. }) = held.take() {
                    guard.finish(&mut st);
                    st.stats.location_hold_unregister_drops += 1;
                }
                return false;
            }
            if now >= st.sandboxes[&src_id].lease_deadline_ms {
                if let Some(HeldUdpDns::Settled { guard, .. }) = held.take() {
                    guard.finish(&mut st);
                }
                st.stats.lease_fenced_drops += 1;
                return false;
            }
            return match held.take() {
                Some(HeldUdpDns::Settled {
                    guard,
                    waiting_on: prev_wait_key,
                    deadline_ms,
                }) => {
                    let same_dst = wait_key == prev_wait_key;
                    guard.rehold(
                        &mut st,
                        HeldItem {
                            src_id,
                            src_gen,
                            waiting_on: wait_key,
                            deadline_ms,
                            frame,
                            payload: HeldPayload::UdpDns {
                                dns_server_ip,
                                client_ip,
                                client_port,
                                query_offset,
                                query_len,
                            },
                        },
                        same_dst,
                    );
                    same_dst
                }
                None => {
                    let deadline_ms = now
                        .saturating_add(self.config.location_hold_ms)
                        .min(MAX_HOLD_DEADLINE_MS);
                    if st.hold_queue.push_new(HeldItem {
                        src_id,
                        src_gen,
                        waiting_on: wait_key,
                        deadline_ms,
                        frame,
                        payload: HeldPayload::UdpDns {
                            dns_server_ip,
                            client_ip,
                            client_port,
                            query_offset,
                            query_len,
                        },
                    }) {
                        st.stats.location_held_frames += 1;
                        self.sync_earliest_hold_deadline(&st);
                    } else {
                        st.stats.location_hold_overflow_drops += 1;
                    }
                    false
                }
                Some(HeldUdpDns::Expired) => unreachable!("allow_pending is false for Expired"),
            };
        }

        let reply_pkt = build_udp_dns_reply(
            dns_server_ip,
            client_ip,
            client_port,
            &outcome.response_wire,
        );

        let mut st = self.state.lock().unwrap();
        if let Some(HeldUdpDns::Settled { guard, .. }) = held.take() {
            guard.finish(&mut st);
        }
        let same_sb = st
            .sandboxes
            .get(&src_id)
            .is_some_and(|sb| sb.registration_gen == src_gen);
        if !same_sb {
            if is_held {
                st.stats.location_hold_unregister_drops += 1;
            }
            return false;
        }
        if now >= st.sandboxes[&src_id].lease_deadline_ms {
            st.stats.lease_fenced_drops += 1;
            return false;
        }
        st.stats.dns_queries_handled += 1;
        if outcome.ambiguous_alias {
            st.stats.dns_ambiguous_alias += 1;
        }
        if is_settled {
            st.stats.location_hold_released += 1;
        } else if is_expired {
            st.stats.location_hold_expired_drops += 1;
        }
        let sb = st.sandboxes.get_mut(&src_id).unwrap();
        for allowance in outcome.learned_allowances {
            sb.policy_engine.record_learned_allowance(
                allowance.dst_ip,
                &allowance.domain,
                allowance.expires_at_ms,
            );
        }
        if let Some(pkt) = reply_pkt {
            let _ = sb.nic.rx_enqueue(NicFrame::new_ip(pkt));
        }
        false
    }

    fn handle_tcp_dns_packet(
        &self,
        src_id: JobId,
        tenant_id: TenantId,
        network_id: u64,
        parsed: &crate::address::ParsedIpPacket,
        raw_pkt: &[u8],
        now: u64,
    ) {
        let (policy, environment_id, mesh_ids, mesh_names) = {
            let st = self.state.lock().unwrap();
            let Some(sb) = st.sandboxes.get(&src_id) else {
                return;
            };
            (
                sb.policy_engine.policy.clone(),
                sb.environment_id,
                sb.mesh_ids,
                sb.mesh_names.clone(),
            )
        };

        let proxy = DnsProxy {
            address_config: &self.config.address_config,
            aliases: self.aliases.as_ref(),
            upstream: self.upstream_dns.as_ref(),
        };

        // Temporarily take tcp_dns table so `resolve_sandbox_network` can query switch state without deadlocking.
        let mut tcp_dns = {
            let mut st = self.state.lock().unwrap();
            let Some(sb) = st.sandboxes.get_mut(&src_id) else {
                return;
            };
            std::mem::take(&mut sb.tcp_dns)
        };

        let allow_pending = self.config.location_hold_ms > 0;
        let had_pending = Cell::new(false);
        let outcome = tcp_dns.handle_tcp_packet_with_pending(
            parsed,
            raw_pkt,
            &proxy,
            Some(src_id),
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
            &mesh_names,
            &policy,
            now,
            allow_pending,
            |id| {
                if allow_pending {
                    self.resolve_sandbox_network_or_pending(id, src_id, now, |_| {
                        had_pending.set(true);
                    })
                } else {
                    self.resolve_sandbox_network(id, src_id, now)
                }
            },
            |_, _| {
                if allow_pending {
                    had_pending.set(true);
                }
            },
            || allow_pending && had_pending.replace(false),
        );

        let mut st = self.state.lock().unwrap();
        if !outcome.replies.is_empty() {
            st.stats.dns_queries_handled += 1;
        }
        st.stats.dns_ambiguous_alias += outcome.ambiguous_aliases;
        st.stats.dns_pending_servfail += outcome.pending_servfails;
        let Some(sb) = st.sandboxes.get_mut(&src_id) else {
            return;
        };
        sb.tcp_dns = tcp_dns;
        for allowance in outcome.learned_allowances {
            sb.policy_engine.record_learned_allowance(
                allowance.dst_ip,
                &allowance.domain,
                allowance.expires_at_ms,
            );
        }
        if now < sb.lease_deadline_ms {
            for pkt in outcome.replies {
                let _ = sb.nic.rx_enqueue(NicFrame::new_ip(pkt));
            }
        } else if !outcome.replies.is_empty() {
            st.stats.lease_fenced_drops += outcome.replies.len() as u64;
        }
    }

    fn resolve_sandbox_network(
        &self,
        id: JobId,
        requester: JobId,
        now: u64,
    ) -> Option<(TenantId, u32, u64, MeshSet)> {
        self.resolve_sandbox_network_or_pending(id, requester, now, |_| {})
    }

    fn resolve_sandbox_network_or_pending(
        &self,
        id: JobId,
        requester: JobId,
        now: u64,
        on_pending: impl FnOnce(JobId),
    ) -> Option<(TenantId, u32, u64, MeshSet)> {
        {
            let st = self.state.lock().unwrap();
            if let Some(sb) = st.sandboxes.get(&id) {
                return Some((sb.tenant_id, sb.environment_id, sb.network_id, sb.mesh_ids));
            }
            if let Some(m) = st.moving_out.get(&id)
                && now < m.grace_until_ms
            {
                return Some((m.tenant_id, m.environment_id, m.network_id, m.mesh_ids));
            }
            if let Some(cached) = st.location_cache.get(id, now) {
                return Some((
                    cached.tenant_id,
                    cached.environment_id,
                    cached.network_id,
                    cached.mesh_ids,
                ));
            }
        }
        match self.locations.lookup_or_pending_for(id, requester) {
            LocationAnswer::Found(loc) => {
                self.state.lock().unwrap().location_cache.upsert(loc, now);
                Some((
                    loc.tenant_id,
                    loc.environment_id,
                    loc.network_id,
                    loc.mesh_ids,
                ))
            }
            LocationAnswer::Pending => {
                on_pending(id);
                None
            }
            LocationAnswer::Absent => None,
        }
    }

    fn forward_sandbox_to_sandbox(
        &self,
        src_id: JobId,
        src_gen: u64,
        dst_id: JobId,
        frame: NicFrame,
        now: u64,
        mut held: Option<(CheckedOutHoldGuard<'_>, u64)>,
    ) -> bool {
        enum PeerAccess {
            Denied,
            Direct,
            Mesh(u64),
        }

        enum RouteDecision {
            LocalDeliver(Arc<dyn NicPort>),
            TunnelTo {
                worker_addr: SocketAddr,
                region_id: u16,
                epoch: PlacementEpoch,
                tunnel_network_id: u64,
            },
            DropSilent,
        }

        let is_held = held.is_some();
        let finish_held =
            |st: &mut SwitchState, held: &mut Option<(CheckedOutHoldGuard<'_>, u64)>| {
                if let Some((guard, _)) = held.take() {
                    guard.finish(st);
                }
            };

        let decision = {
            let mut st = self.state.lock().unwrap();
            let Some(src_sb) = st
                .sandboxes
                .get(&src_id)
                .filter(|sb| sb.registration_gen == src_gen)
            else {
                if is_held {
                    finish_held(&mut st, &mut held);
                    st.stats.location_hold_unregister_drops += 1;
                }
                return false;
            };
            if now >= src_sb.lease_deadline_ms {
                finish_held(&mut st, &mut held);
                st.stats.lease_fenced_drops += 1;
                return false;
            }
            let src_network = src_sb.network_id;

            let check_peer = |peer_tenant: TenantId,
                              peer_env: u32,
                              peer_net: u64,
                              peer_meshes: &MeshSet,
                              st: &SwitchState|
             -> PeerAccess {
                if src_network == peer_net {
                    return PeerAccess::Direct;
                }
                let Some(src) = st.sandboxes.get(&src_id) else {
                    return PeerAccess::Denied;
                };
                if src.tenant_id != peer_tenant || src.environment_id != peer_env {
                    return PeerAccess::Denied;
                }
                match src.mesh_ids.first_shared(peer_meshes) {
                    Some(mesh_id) => PeerAccess::Mesh(mesh_id),
                    None => PeerAccess::Denied,
                }
            };

            // Fast path: destination is a local sandbox on this worker!
            if let Some(dst) = st.sandboxes.get(&dst_id) {
                let dst_deadline = dst.lease_deadline_ms;
                let access = if src_network == dst.network_id {
                    PeerAccess::Direct
                } else {
                    check_peer(
                        dst.tenant_id,
                        dst.environment_id,
                        dst.network_id,
                        &dst.mesh_ids,
                        &st,
                    )
                };
                if matches!(access, PeerAccess::Denied) {
                    finish_held(&mut st, &mut held);
                    st.stats.cross_tenant_drops += 1;
                    RouteDecision::DropSilent
                } else if now >= dst_deadline {
                    finish_held(&mut st, &mut held);
                    st.stats.lease_fenced_drops += 1;
                    RouteDecision::DropSilent
                } else {
                    let dst = st.sandboxes.get_mut(&dst_id).unwrap();
                    if !dst.rx_limiter.allow(frame.payload.len() as u64, 1, now) {
                        finish_held(&mut st, &mut held);
                        st.stats.rate_limited_drops += 1;
                        RouteDecision::DropSilent
                    } else {
                        let dst_nic = Arc::clone(&dst.nic);
                        finish_held(&mut st, &mut held);
                        st.stats.local_forwarded_frames += 1;
                        if matches!(access, PeerAccess::Mesh(_)) {
                            st.stats.mesh_forwarded_frames += 1;
                        }
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::LocalDeliver(dst_nic)
                    }
                }
            } else if let Some(moving) = st.moving_out.get(&dst_id)
                && now < moving.grace_until_ms
            {
                let (addr, reg, ep) = (
                    moving.target_addr,
                    moving.target_region_id,
                    moving.new_epoch,
                );
                let access = if src_network == moving.network_id {
                    PeerAccess::Direct
                } else {
                    check_peer(
                        moving.tenant_id,
                        moving.environment_id,
                        moving.network_id,
                        &moving.mesh_ids,
                        &st,
                    )
                };
                finish_held(&mut st, &mut held);
                match access {
                    PeerAccess::Denied => {
                        st.stats.cross_tenant_drops += 1;
                        RouteDecision::DropSilent
                    }
                    PeerAccess::Direct => {
                        st.stats.move_out_stragglers_forwarded += 1;
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::TunnelTo {
                            worker_addr: addr,
                            region_id: reg,
                            epoch: ep,
                            tunnel_network_id: src_network,
                        }
                    }
                    PeerAccess::Mesh(mesh_id) => {
                        st.stats.move_out_stragglers_forwarded += 1;
                        st.stats.mesh_forwarded_frames += 1;
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::TunnelTo {
                            worker_addr: addr,
                            region_id: reg,
                            epoch: ep,
                            tunnel_network_id: mesh_id,
                        }
                    }
                }
            } else if let Some(cached) = st.location_cache.get_ref(dst_id, now) {
                let (addr, reg, ep) = (cached.worker_addr, cached.region_id, cached.epoch);
                let access = if src_network == cached.network_id {
                    PeerAccess::Direct
                } else {
                    check_peer(
                        cached.tenant_id,
                        cached.environment_id,
                        cached.network_id,
                        &cached.mesh_ids,
                        &st,
                    )
                };
                finish_held(&mut st, &mut held);
                match access {
                    PeerAccess::Denied => {
                        st.stats.cross_tenant_drops += 1;
                        RouteDecision::DropSilent
                    }
                    PeerAccess::Direct => {
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::TunnelTo {
                            worker_addr: addr,
                            region_id: reg,
                            epoch: ep,
                            tunnel_network_id: src_network,
                        }
                    }
                    PeerAccess::Mesh(mesh_id) => {
                        st.stats.mesh_forwarded_frames += 1;
                        if is_held {
                            st.stats.location_hold_released += 1;
                        }
                        RouteDecision::TunnelTo {
                            worker_addr: addr,
                            region_id: reg,
                            epoch: ep,
                            tunnel_network_id: mesh_id,
                        }
                    }
                }
            } else {
                // Drop lock to query LocationLookup
                drop(st);
                let answer = self.locations.lookup_or_pending_for(dst_id, src_id);
                let mut st = self.state.lock().unwrap();
                match answer {
                    LocationAnswer::Found(loc) => {
                        st.location_cache.upsert(loc, now);
                        let Some(src_sb) = st
                            .sandboxes
                            .get(&src_id)
                            .filter(|sb| sb.registration_gen == src_gen)
                        else {
                            if is_held {
                                finish_held(&mut st, &mut held);
                                st.stats.location_hold_unregister_drops += 1;
                            }
                            return false;
                        };
                        if now >= src_sb.lease_deadline_ms {
                            finish_held(&mut st, &mut held);
                            st.stats.lease_fenced_drops += 1;
                            return false;
                        }
                        let access = if src_network == loc.network_id {
                            PeerAccess::Direct
                        } else {
                            check_peer(
                                loc.tenant_id,
                                loc.environment_id,
                                loc.network_id,
                                &loc.mesh_ids,
                                &st,
                            )
                        };
                        finish_held(&mut st, &mut held);
                        match access {
                            PeerAccess::Denied => {
                                st.stats.cross_tenant_drops += 1;
                                RouteDecision::DropSilent
                            }
                            PeerAccess::Direct => {
                                if is_held {
                                    st.stats.location_hold_released += 1;
                                }
                                RouteDecision::TunnelTo {
                                    worker_addr: loc.worker_addr,
                                    region_id: loc.region_id,
                                    epoch: loc.epoch,
                                    tunnel_network_id: src_network,
                                }
                            }
                            PeerAccess::Mesh(mesh_id) => {
                                st.stats.mesh_forwarded_frames += 1;
                                if is_held {
                                    st.stats.location_hold_released += 1;
                                }
                                RouteDecision::TunnelTo {
                                    worker_addr: loc.worker_addr,
                                    region_id: loc.region_id,
                                    epoch: loc.epoch,
                                    tunnel_network_id: mesh_id,
                                }
                            }
                        }
                    }
                    LocationAnswer::Absent => {
                        finish_held(&mut st, &mut held);
                        st.stats.location_miss_drops += 1;
                        return false;
                    }
                    LocationAnswer::Pending => {
                        if self.config.location_hold_ms == 0 {
                            finish_held(&mut st, &mut held);
                            st.stats.location_miss_drops += 1;
                            return false;
                        }
                        let Some(src_sb) = st
                            .sandboxes
                            .get(&src_id)
                            .filter(|sb| sb.registration_gen == src_gen)
                        else {
                            if is_held {
                                finish_held(&mut st, &mut held);
                                st.stats.location_hold_unregister_drops += 1;
                            }
                            return false;
                        };
                        if now >= src_sb.lease_deadline_ms {
                            finish_held(&mut st, &mut held);
                            st.stats.lease_fenced_drops += 1;
                            return false;
                        }
                        return match held.take() {
                            Some((guard, deadline_ms)) => {
                                if now >= deadline_ms {
                                    guard.finish(&mut st);
                                    st.stats.location_hold_expired_drops += 1;
                                    false
                                } else {
                                    guard.rehold(
                                        &mut st,
                                        HeldItem {
                                            src_id,
                                            src_gen,
                                            waiting_on: HoldKey::Location(dst_id),
                                            deadline_ms,
                                            frame,
                                            payload: HeldPayload::Data { dst_id },
                                        },
                                        true,
                                    );
                                    true
                                }
                            }
                            None => {
                                let deadline_ms = now
                                    .saturating_add(self.config.location_hold_ms)
                                    .min(MAX_HOLD_DEADLINE_MS);
                                if st.hold_queue.push_new(HeldItem {
                                    src_id,
                                    src_gen,
                                    waiting_on: HoldKey::Location(dst_id),
                                    deadline_ms,
                                    frame,
                                    payload: HeldPayload::Data { dst_id },
                                }) {
                                    st.stats.location_held_frames += 1;
                                    self.sync_earliest_hold_deadline(&st);
                                } else {
                                    st.stats.location_hold_overflow_drops += 1;
                                }
                                false
                            }
                        };
                    }
                }
            }
        };

        match decision {
            RouteDecision::LocalDeliver(dst_nic) => {
                // Same-worker fast path preserves 64 KiB GSO frames without segmenting!
                let mut forwarded = frame;
                forwarded.header.flags = forwarded
                    .header
                    .flags
                    .union(NicFrameFlags::CSUM_RX_VERIFIED);
                let _ = dst_nic.rx_enqueue(forwarded);
            }
            RouteDecision::TunnelTo {
                worker_addr,
                region_id,
                epoch,
                tunnel_network_id,
            } => {
                // Inner TCP GSO segmentation before UDP tunnel encapsulation!
                let segments = segment_tcp_gso(&frame);
                if segments.len() > 1 {
                    self.state.lock().unwrap().stats.gso_segments_emitted += segments.len() as u64;
                }
                for seg in segments {
                    let _ = self.send_tunnel_packet(
                        worker_addr,
                        TunnelMessageType::Data,
                        TunnelFlags::NONE,
                        tunnel_network_id,
                        dst_id,
                        region_id,
                        epoch,
                        &seg,
                    );
                }
            }
            RouteDecision::DropSilent => {}
        }
        false
    }

    fn handle_external_egress(
        &self,
        src_id: JobId,
        src_network: u64,
        parsed: &crate::address::ParsedIpPacket,
        frame: NicFrame,
        now: u64,
    ) {
        // Destinations no tenant rule can allow, then the worker-registered source and the
        // sandbox's egress policy.
        let (target_region_id, sandbox_epoch, packets_to_send) = {
            let mut st = self.state.lock().unwrap();
            match self.config.refused_egress(parsed) {
                Some(EgressRefusal::Denied) => {
                    return st.stats.egress_denied_destination_drops += 1;
                }
                Some(EgressRefusal::ProtectedRange) => {
                    return st.stats.egress_protected_range_drops += 1;
                }
                None => {}
            }
            let Some(sb) = st.sandboxes.get_mut(&src_id) else {
                return;
            };

            let target_region = match validate_egress_source(
                parsed,
                &sb.egress_blocks,
                &sb.dedicated_ingress_ips,
            ) {
                Ok(region) => region,
                Err(_) => {
                    st.stats.spoofed_egress_drops += 1;
                    return;
                }
            };

            let (epoch, tenant_id) = (sb.epoch, sb.tenant_id);
            let decision = sb
                .policy_engine
                .evaluate_egress(parsed, frame.payload.clone(), now);
            match decision {
                EgressDecision::Allow(pkts) => {
                    if let Some(uplink) = self.egress_uplink.get() {
                        if !uplink.is_running() {
                            st.stats.egress_uplink_down_drops += pkts.len() as u64;
                            return;
                        }
                        st.stats.egress_uplink_frames += pkts.len() as u64;
                        for pkt in pkts {
                            let mut header = frame.header;
                            header.payload_len = pkt.len() as u32;
                            uplink.send(
                                src_id,
                                tenant_id,
                                NicFrame {
                                    header,
                                    payload: pkt,
                                },
                            );
                        }
                        return;
                    }
                    (target_region, epoch, pkts)
                }
                EgressDecision::Hold => return,
                EgressDecision::Deny(_) => {
                    st.stats.egress_policy_drops += 1;
                    return;
                }
            }
        };

        let edge_addr = self
            .config
            .edge_addrs
            .get(&target_region_id)
            .copied()
            .or(self.config.default_edge_addr);

        let is_gso = frame.header.flags.is_gso() || frame.header.gso_mss > 0;
        for pkt in packets_to_send {
            let segments = if is_gso {
                let gso_frame = NicFrame {
                    header: frame.header,
                    payload: pkt,
                };
                let segs = segment_tcp_gso(&gso_frame);
                if segs.len() > 1 {
                    self.state.lock().unwrap().stats.gso_segments_emitted += segs.len() as u64;
                }
                segs
            } else {
                vec![pkt]
            };

            for seg in segments {
                if let Some(edge) = edge_addr {
                    let _ = self.send_tunnel_packet(
                        edge,
                        TunnelMessageType::Data,
                        TunnelFlags::EGRESS_OUTBOUND,
                        src_network,
                        src_id,
                        target_region_id,
                        sandbox_epoch,
                        &seg,
                    );
                }
                if let Some(sink) = &self.egress_sink {
                    sink.on_egress(EgressPacket {
                        job_id: src_id,
                        target_region_id,
                        payload: seg,
                    });
                }
                let mut st = self.state.lock().unwrap();
                st.stats.egress_forwarded_datagrams += 1;
                if edge_addr.is_none() && self.egress_sink.is_none() {
                    st.stats.egress_no_route_drops += 1;
                }
            }
        }
    }

    // ------------------------------------------------------------------------
    // Tunnel RX Path (Peer Switch / Edge -> Switch)
    // ------------------------------------------------------------------------

    /// Poll the inbound UDP tunnel socket, authenticate/decrypt packets, enforce
    /// destination cross-tenant & epoch & lease checks, handle `Moved` control
    /// frames, buffer move-in traffic, forward stragglers, and coalesce TCP RX via GRO.
    ///
    /// For mesh traffic, tenant and environment equality are checked at the source;
    /// the tunnel header carries no environment field and the destination re-validates
    /// membership against its own mesh set only.
    ///
    /// # Concurrency
    ///
    /// Part of the single-caller dataplane contract shared with [`Self::run`], [`Self::poll_once`],
    /// and [`Self::poll_sandbox_tx`]: call from only one thread at a time and never concurrently
    /// with [`Self::run`]. Per-destination FIFO ordering of held frames and the settle-before-hold
    /// hand-off of settled IDs rely on a single dataplane caller.
    pub fn poll_tunnel_rx(&self) -> usize {
        self.drain_tunnel_rx().0
    }

    /// [`Self::poll_tunnel_rx`], also returning whether the socket reported it would block.
    fn drain_tunnel_rx(&self) -> (usize, bool) {
        let now = self.clock.now_ms();
        let mut buf = self.tunnel_rx_buf.lock().unwrap();
        let mut received = 0usize;
        let mut gro_touched: Vec<JobId> = Vec::new();
        let mut drained = false;

        for _ in 0..self.config.rx_batch_size {
            let (len, peer_addr) = match self.transport.try_recv_from(&mut buf) {
                Ok(Some(got)) => got,
                Ok(None) => {
                    drained = true;
                    break;
                }
                Err(_) => {
                    self.state.lock().unwrap().stats.tunnel_recv_errors += 1;
                    break;
                }
            };
            received += 1;
            self.process_tunnel_datagram(&buf[..len], peer_addr, now, &mut gro_touched);
        }

        // Flush GRO buckets at end of RX batch so coalescing adds zero idle latency!
        if !gro_touched.is_empty() {
            let mut st = self.state.lock().unwrap();
            for id in gro_touched {
                let mut flushed = Vec::new();
                let delivered_nic = if let Some(sb) = st.sandboxes.get_mut(&id) {
                    sb.gro.flush_all(&mut flushed);
                    if flushed.is_empty() {
                        None
                    } else if now >= sb.lease_deadline_ms {
                        st.stats.lease_fenced_drops += flushed.len() as u64;
                        None
                    } else {
                        Some(Arc::clone(&sb.nic))
                    }
                } else {
                    None
                };

                if let Some(nic) = delivered_nic {
                    let count = nic.rx_enqueue_batch(&flushed);
                    st.stats.gro_frames_delivered += count as u64;
                }
            }
        }
        self.flush_tunnel_tx();

        (received, drained)
    }

    fn edge_sender(
        &self,
        st: &mut SwitchState,
        header: &TunnelHeader,
        peer_addr: SocketAddr,
    ) -> Option<EdgeSender> {
        if self.config.authenticated_edges.contains(&peer_addr) {
            return Some(EdgeSender::ListedEdge);
        }
        let live_source = |grant: Option<(SocketAddr, u64)>| {
            grant.is_some_and(|(source, until)| source == peer_addr && self.clock.now_ms() < until)
        };
        let authorized = if let Some(sb) = st.sandboxes.get(&header.job_id) {
            live_source(sb.migration_source)
        } else if let Some(pending) = st.pending_move_in.get(&header.job_id) {
            pending.authorized_source == Some(peer_addr)
        } else {
            st.moving_out
                .get(&header.job_id)
                .is_some_and(|moving| live_source(moving.migration_source))
        };
        if authorized {
            return Some(EdgeSender::MigrationSource);
        }
        if header.flags.contains(TunnelFlags::EDGE_INGRESS) {
            st.stats.edge_ingress_unauthenticated_drops += 1;
        } else if header.flags.contains(TunnelFlags::CONTROL_ENDPOINT) {
            st.stats.unauthenticated_control_drops += 1;
        } else if header.flags.contains(TunnelFlags::DEDICATED_INGRESS) {
            st.stats.unauthenticated_dedicated_ingress_drops += 1;
        } else {
            st.stats.unauthenticated_egress_return_drops += 1;
        }
        None
    }

    /// Decode and deliver one inbound tunnel datagram.
    ///
    /// For mesh traffic, tenant and environment equality are checked at the source;
    /// the tunnel header carries no environment field and the destination re-validates
    /// membership against its own mesh set only.
    fn process_tunnel_datagram(
        &self,
        datagram: &[u8],
        peer_addr: SocketAddr,
        now: u64,
        gro_touched: &mut Vec<JobId>,
    ) {
        let (header, payload) = match decode_tunnel_datagram(
            datagram,
            self.config.region_id,
            &self.config.tunnel_crypto,
        ) {
            Ok(decoded) => decoded,
            Err(_) => {
                self.state.lock().unwrap().stats.crypto_auth_drops += 1;
                return;
            }
        };

        self.state.lock().unwrap().stats.tunnel_rx_datagrams += 1;

        // 1. Control frames (`Moved` & `UnknownSandbox`) updating peer location cache.
        match header.msg_type {
            TunnelMessageType::Moved => {
                if let Ok(moved) = MovedPayload::decode(&payload) {
                    let mut st = self.state.lock().unwrap();
                    st.stats.moved_control_received += 1;
                    st.location_cache.apply_moved(
                        header.job_id,
                        moved.new_worker_id,
                        moved.new_worker_addr,
                        moved.new_region_id,
                        moved.new_epoch,
                        now,
                    );
                }
                return;
            }
            TunnelMessageType::UnknownSandbox => {
                let mut st = self.state.lock().unwrap();
                if let Some(cached) = st.location_cache.get(header.job_id, now)
                    && header.epoch >= cached.epoch
                {
                    st.location_cache.remove(header.job_id);
                }
                return;
            }
            TunnelMessageType::Data | TunnelMessageType::HairpinEncap => {}
        }

        let dst_id = header.job_id;
        let is_control = header.flags.contains(TunnelFlags::CONTROL_ENDPOINT);
        let is_dedicated_ingress = header.flags.contains(TunnelFlags::DEDICATED_INGRESS);
        let is_egress_return = header.flags.contains(TunnelFlags::EGRESS_RETURN);
        let is_edge_ingress = header.flags.contains(TunnelFlags::EDGE_INGRESS);

        let edge_only = is_edge_ingress || is_control || is_dedicated_ingress || is_egress_return;

        // Determine action under switch lock.
        enum RxAction {
            Handled,
            ForwardStraggler {
                target_addr: SocketAddr,
                target_worker_id: WorkerId,
                target_region_id: u16,
                new_epoch: PlacementEpoch,
                data_network_id: u64,
                home_network_id: u64,
                payload: Vec<u8>,
            },
            NotifyMovedOnly {
                target_addr: SocketAddr,
                target_worker_id: WorkerId,
                target_region_id: u16,
                new_epoch: PlacementEpoch,
                home_network_id: u64,
            },
        }

        let action = {
            let mut st = self.state.lock().unwrap();

            let sender = if edge_only {
                let Some(sender) = self.edge_sender(&mut st, &header, peer_addr) else {
                    return;
                };
                Some(sender)
            } else {
                None
            };

            let direct_edge_src = if is_edge_ingress {
                if is_control
                    || is_dedicated_ingress
                    || is_egress_return
                    || header.flags.contains(TunnelFlags::HAIRPIN_RETURN)
                    || header.flags.contains(TunnelFlags::ENCRYPTED)
                    || header.msg_type != TunnelMessageType::Data
                    || header.src_region_id != self.config.region_id
                    || header.dst_region_id != self.config.region_id
                {
                    st.stats.edge_ingress_invalid_drops += 1;
                    return;
                }
                let expected_dst = self.config.address_config.sandbox_ipv6(dst_id);
                match parse_ip_packet(&payload).map(|p| (p.src_ip, p.dst_ip)) {
                    Some((IpAddr::V6(src_v6), IpAddr::V6(dst_v6)))
                        if dst_v6 == expected_dst
                            && self.config.address_config.is_edge_ingress_ipv6(src_v6) =>
                    {
                        (sender == Some(EdgeSender::ListedEdge)).then_some(src_v6)
                    }
                    _ => {
                        st.stats.edge_ingress_invalid_drops += 1;
                        return;
                    }
                }
            } else {
                None
            };

            // Drop an edge source with none of the four edge-only flags before delivery or buffering.
            // Inspect the fixed IPv6 header without parsing the transport header for GRO.
            let unflagged_edge_source = || {
                !edge_only
                    && payload.first_chunk::<40>().is_some_and(|ip| {
                        ip[0] >> 4 == 6
                            && ip[8..14] == self.config.address_config.edge_ingress_prefix
                    })
            };

            // Case A: Local registered destination sandbox.
            if let Some(sb) = st.sandboxes.get_mut(&dst_id) {
                if unflagged_edge_source() {
                    st.stats.unflagged_edge_ingress_source_drops += 1;
                    RxAction::Handled
                } else if header.epoch < sb.epoch {
                    st.stats.stale_epoch_drops += 1;
                    RxAction::Handled
                } else if !edge_only
                    && header.network_id != sb.network_id
                    && !sb.mesh_ids.contains(header.network_id)
                {
                    // Destination switch ALWAYS re-validates network_id (or mesh membership).
                    // The tunnel header has no tenant or environment field and gains none:
                    // tenant and environment equality are enforced at the source switch, and
                    // the destination re-validates the carried mesh_id against its own mesh set.
                    st.stats.cross_tenant_drops += 1;
                    RxAction::Handled
                } else if now >= sb.lease_deadline_ms {
                    // Inline monotonic lease fence!
                    st.stats.lease_fenced_drops += 1;
                    RxAction::Handled
                } else if !sb.rx_limiter.allow(payload.len() as u64, 1, now) {
                    st.stats.rate_limited_drops += 1;
                    RxAction::Handled
                } else if is_control {
                    let _ = sb.nic.rx_enqueue(NicFrame::new_control(payload));
                    st.stats.control_endpoint_delivered += 1;
                    RxAction::Handled
                } else {
                    let extra_flags = if is_dedicated_ingress {
                        NicFrameFlags::DEDICATED_INGRESS
                    } else {
                        NicFrameFlags::NORMAL
                    };
                    let mut ready = Vec::new();
                    sb.gro.push(payload, extra_flags, &mut ready);
                    let delivered = if !ready.is_empty() {
                        sb.nic.rx_enqueue_batch(&ready)
                    } else {
                        0
                    };
                    let has_pending_gro = sb.gro.pending_flows() > 0;
                    st.stats.gro_frames_delivered += delivered as u64;
                    if is_edge_ingress {
                        st.stats.edge_ingress_delivered += 1;
                    }
                    if let Some(edge_src) = direct_edge_src {
                        st.edge_ingress_peers.record(edge_src, peer_addr);
                    }
                    if has_pending_gro && !gro_touched.contains(&dst_id) {
                        gro_touched.push(dst_id);
                    }
                    RxAction::Handled
                }
            }
            // Case B: Target switch buffering frames during L4 move-in before attach.
            // Destination re-validates mesh membership only; the tunnel header carries no
            // environment field (checked at the source switch).
            else if let Some(pending) = st.pending_move_in.get_mut(&dst_id) {
                if unflagged_edge_source() {
                    st.stats.unflagged_edge_ingress_source_drops += 1;
                } else if header.epoch < pending.expected_epoch {
                    st.stats.stale_epoch_drops += 1;
                } else if !edge_only
                    && header.network_id != pending.network_id
                    && !pending.mesh_ids.contains(header.network_id)
                {
                    st.stats.cross_tenant_drops += 1;
                } else if pending.buffered.len() < pending.cap {
                    let frame_flags = if is_control {
                        NicFrameFlags::CONTROL_ENDPOINT
                    } else if is_dedicated_ingress {
                        NicFrameFlags::DEDICATED_INGRESS
                    } else {
                        NicFrameFlags::NORMAL
                    };
                    let frame = NicFrame {
                        header: VirtNicFrameHeader::new(frame_flags, payload.len() as u32, 0),
                        payload,
                    };
                    pending.buffered.push_back(frame);
                    st.stats.move_in_buffered_frames += 1;
                    if let Some(edge_src) = direct_edge_src {
                        st.edge_ingress_peers.record(edge_src, peer_addr);
                    }
                }
                RxAction::Handled
            }
            // Case C: Source switch straggler forwarding during bounded grace period (L4).
            else if let Some(moving) = st.moving_out.get(&dst_id)
                && now < moving.grace_until_ms
            {
                if is_edge_ingress {
                    let act = RxAction::NotifyMovedOnly {
                        target_addr: moving.target_addr,
                        target_worker_id: moving.target_worker_id,
                        target_region_id: moving.target_region_id,
                        new_epoch: moving.new_epoch,
                        home_network_id: moving.network_id,
                    };
                    st.stats.edge_ingress_moved_notified += 1;
                    act
                } else if !is_control
                    && !is_dedicated_ingress
                    && !is_egress_return
                    && header.network_id != moving.network_id
                    && !moving.mesh_ids.contains(header.network_id)
                {
                    st.stats.cross_tenant_drops += 1;
                    RxAction::Handled
                } else {
                    let data_network_id = if !is_control
                        && !is_dedicated_ingress
                        && !is_egress_return
                        && moving.mesh_ids.contains(header.network_id)
                    {
                        header.network_id
                    } else {
                        moving.network_id
                    };
                    let act = RxAction::ForwardStraggler {
                        target_addr: moving.target_addr,
                        target_worker_id: moving.target_worker_id,
                        target_region_id: moving.target_region_id,
                        new_epoch: moving.new_epoch,
                        data_network_id,
                        home_network_id: moving.network_id,
                        payload,
                    };
                    st.stats.move_out_stragglers_forwarded += 1;
                    act
                }
            } else {
                // Unknown sandbox: drop silently (no existence oracle).
                if is_edge_ingress {
                    st.stats.edge_ingress_invalid_drops += 1;
                }
                RxAction::Handled
            }
        };

        match action {
            RxAction::Handled => {}
            RxAction::ForwardStraggler {
                target_addr,
                target_worker_id,
                target_region_id,
                new_epoch,
                data_network_id,
                home_network_id,
                payload,
            } => {
                let fwd_flags = if is_control {
                    TunnelFlags::CONTROL_ENDPOINT
                } else if is_dedicated_ingress {
                    TunnelFlags::DEDICATED_INGRESS
                } else if is_egress_return {
                    TunnelFlags::EGRESS_RETURN
                } else {
                    TunnelFlags::NONE
                };

                let _ = self.send_tunnel_packet(
                    target_addr,
                    TunnelMessageType::Data,
                    fwd_flags,
                    data_network_id,
                    dst_id,
                    target_region_id,
                    new_epoch,
                    &payload,
                );

                self.send_moved_control(
                    peer_addr,
                    header.src_region_id,
                    dst_id,
                    home_network_id,
                    target_worker_id,
                    target_addr,
                    target_region_id,
                    new_epoch,
                );
            }
            RxAction::NotifyMovedOnly {
                target_addr,
                target_worker_id,
                target_region_id,
                new_epoch,
                home_network_id,
            } => {
                self.send_moved_control(
                    peer_addr,
                    header.src_region_id,
                    dst_id,
                    home_network_id,
                    target_worker_id,
                    target_addr,
                    target_region_id,
                    new_epoch,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_moved_control(
        &self,
        peer_addr: SocketAddr,
        peer_region_id: u16,
        job_id: JobId,
        home_network_id: u64,
        target_worker_id: WorkerId,
        target_addr: SocketAddr,
        target_region_id: u16,
        new_epoch: PlacementEpoch,
    ) {
        // Notify peer/edge with canonical `Moved` control frame so its cache advances!
        let moved = MovedPayload {
            new_worker_id: target_worker_id,
            new_epoch,
            new_region_id: target_region_id,
            new_worker_addr: target_addr,
        };
        let moved_bytes = moved.encode();
        if self
            .send_tunnel_packet(
                peer_addr,
                TunnelMessageType::Moved,
                TunnelFlags::NONE,
                home_network_id,
                job_id,
                peer_region_id,
                new_epoch,
                &moved_bytes,
            )
            .is_ok()
        {
            self.state.lock().unwrap().stats.moved_control_sent += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_tunnel_packet(
        &self,
        dst_addr: SocketAddr,
        msg_type: TunnelMessageType,
        flags: TunnelFlags,
        network_id: u64,
        job_id: JobId,
        dst_region_id: u16,
        epoch: PlacementEpoch,
        payload: &[u8],
    ) -> Result<(), SwitchError> {
        let hdr = TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type,
            flags,
            job_id,
            src_region_id: self.config.region_id,
            dst_region_id,
            network_id,
            epoch,
            payload_len: payload.len() as u32,
        };
        let wire =
            encode_tunnel_datagram(hdr, payload, &self.config.tunnel_crypto, &self.nonce_gen)
                .map_err(SwitchError::Tunnel)?;
        if self.config.tunnel_tx_gso && msg_type == TunnelMessageType::Data {
            let mut run = self.tunnel_tx.lock().unwrap();
            if run.count > 0 && !run.fits(dst_addr, wire.len()) {
                self.send_run(run);
                run = self.tunnel_tx.lock().unwrap();
            }
            run.push(dst_addr, &wire);
            return Ok(());
        }
        self.flush_tunnel_tx();
        match self.transport.send_to(dst_addr, &wire) {
            Ok(_) => {
                self.state.lock().unwrap().stats.tunnel_tx_datagrams += 1;
                Ok(())
            }
            Err(e) => {
                self.state.lock().unwrap().stats.tunnel_tx_failed_datagrams += 1;
                Err(SwitchError::Tunnel(e))
            }
        }
    }

    // ------------------------------------------------------------------------
    // Internal Live-Upgrade Handover Hooks (M8, consumed by `crate::upgrade`)
    // ------------------------------------------------------------------------

    pub(crate) fn policy_token_key(&self) -> &[u8; 32] {
        &self.config.policy_token_key
    }

    pub(crate) fn tunnel_handover_socket(&self) -> Option<BorrowedFd<'_>> {
        self.transport.handover_socket()
    }

    pub(crate) fn snapshot_for_upgrade(&self) -> UpgradePrepareSnapshot {
        let now = self.clock.now_ms();
        let st = self.state.lock().unwrap();
        let mut sandboxes: Vec<UpgradeSandboxSnapshot> = st
            .sandboxes
            .values()
            .map(|sb| {
                let exported =
                    sb.policy_engine
                        .export_state(sb.job_id, sb.tenant_id, sb.network_id, now);
                let sealed_state_token =
                    seal_sandbox_state(&exported, &self.config.policy_token_key, now);
                let shm_nic = sb.nic.as_shm_nic().map(|_| Arc::clone(&sb.nic));
                UpgradeSandboxSnapshot {
                    job_id: sb.job_id,
                    registration_gen: sb.registration_gen,
                    tenant_id: sb.tenant_id,
                    environment_id: sb.environment_id,
                    network_id: sb.network_id,
                    mesh_ids: sb.mesh_ids,
                    mesh_names: sb.mesh_names.clone(),
                    epoch: sb.epoch,
                    remaining_lease_ms: sb.lease_deadline_ms.saturating_sub(now),
                    egress_blocks: sb.egress_blocks.clone(),
                    dedicated_ingress_ips: sb.dedicated_ingress_ips.clone(),
                    egress_policy: sb.policy_engine.policy.clone(),
                    rate_limits: sb.tx_limiter.limits(),
                    sealed_state_token,
                    shm_nic,
                }
            })
            .collect();
        sandboxes.sort_by_key(|s| (s.job_id.shard, s.job_id.sequence));
        let location_entries = st.location_cache.export_fresh(now);
        UpgradePrepareSnapshot {
            sandboxes,
            location_entries,
        }
    }

    pub(crate) fn retire_for_upgrade_commit(
        &self,
    ) -> Result<UpgradeCommitSnapshot, crate::shm_nic::ShmNicError> {
        let now = self.clock.now_ms();
        let mut st = self.state.lock().unwrap();
        let mut ids: Vec<JobId> = st.sandboxes.keys().copied().collect();
        ids.sort_by_key(|id| (id.shard, id.sequence));

        let mut deltas = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(mut sb) = self.remove_sandbox(&mut st, id) else {
                continue;
            };
            // Flush any buffered GRO buckets into the RX ring before detaching so no
            // coalesced segments are lost across the switch swap.
            let mut gro_flushed = Vec::new();
            sb.gro.flush_all(&mut gro_flushed);
            if !gro_flushed.is_empty() && now < sb.lease_deadline_ms {
                sb.nic.rx_enqueue_batch(&gro_flushed);
            }

            let exported =
                sb.policy_engine
                    .export_state(sb.job_id, sb.tenant_id, sb.network_id, now);
            let sealed_state_token =
                seal_sandbox_state(&exported, &self.config.policy_token_key, now);
            let shm_cursors = if let Some(shm) = sb.nic.as_shm_nic() {
                Some(shm.detach_for_handover()?)
            } else {
                None
            };
            deltas.push(UpgradeSandboxCommitDelta {
                job_id: sb.job_id,
                registration_gen: sb.registration_gen,
                environment_id: sb.environment_id,
                mesh_ids: sb.mesh_ids,
                mesh_names: sb.mesh_names,
                remaining_lease_ms: sb.lease_deadline_ms.saturating_sub(now),
                sealed_state_token,
                shm_cursors,
            });
        }

        let location_entries = st.location_cache.export_fresh(now);
        st.moving_out.clear();
        st.pending_move_in.clear();
        drop(st);

        // Mark this retired switch stopped and discard any buffered settles so late callbacks on
        // a still-alive `Arc<Switch>` cannot grow `settled_waiters`.
        self.stop.store(true, Ordering::Release);
        {
            let mut settled = self
                .settled_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            settled.keys = HashSet::new();
            settled.overflowed = false;
            self.has_settled_waiters.store(false, Ordering::Release);
        }

        Ok(UpgradeCommitSnapshot {
            sandboxes: deltas,
            location_entries,
        })
    }

    pub(crate) fn install_upgraded_location_entries(
        &self,
        entries: &[(LocationEntry, u64)],
        anchor_ms: u64,
    ) {
        let mut st = self.state.lock().unwrap();
        for &(entry, remaining_ttl_ms) in entries {
            st.location_cache
                .upsert_with_remaining_ttl(entry, remaining_ttl_ms, anchor_ms);
        }
    }

    /// Send the queued tunnel datagrams ([`SwitchConfig::tunnel_tx_gso`]).
    fn flush_tunnel_tx(&self) {
        if self.config.tunnel_tx_gso {
            self.send_run(self.tunnel_tx.lock().unwrap());
        }
    }

    fn send_run(&self, mut run: std::sync::MutexGuard<'_, TunnelTxRun>) {
        let Some(dst) = run.dst.take() else {
            return;
        };
        let total = run.count;
        let batched = total > 1;
        let sent = if batched {
            let sent = self.transport.send_segments(dst, &run.buf, run.seg);
            debug_assert!(sent <= total, "transport sent {sent} of {total} datagrams");
            sent.min(total)
        } else {
            usize::from(self.transport.send_to(dst, &run.buf).is_ok())
        };
        run.buf.clear();
        run.count = 0;
        run.closed = false;
        drop(run);
        let mut st = self.state.lock().unwrap();
        st.stats.tunnel_tx_datagrams += sent as u64;
        st.stats.tunnel_tx_failed_datagrams += (total - sent) as u64;
        st.stats.tunnel_tx_batched_sends += u64::from(batched);
    }
}

impl EgressReturn for Switch {
    fn deliver(&self, job_id: JobId, frame: NicFrame) -> Result<(), ReturnError> {
        self.deliver_egress_return(job_id, frame)
    }
}

pub(crate) struct UpgradeSandboxSnapshot {
    pub(crate) job_id: JobId,
    pub(crate) registration_gen: u64,
    pub(crate) tenant_id: TenantId,
    pub(crate) environment_id: u32,
    pub(crate) network_id: u64,
    pub(crate) mesh_ids: MeshSet,
    pub(crate) mesh_names: MeshNames,
    pub(crate) epoch: PlacementEpoch,
    pub(crate) remaining_lease_ms: u64,
    pub(crate) egress_blocks: Vec<EgressBlock>,
    pub(crate) dedicated_ingress_ips: Vec<DedicatedIngressIp>,
    pub(crate) egress_policy: EgressPolicy,
    pub(crate) rate_limits: RateLimits,
    pub(crate) sealed_state_token: Vec<u8>,
    pub(crate) shm_nic: Option<Arc<dyn NicPort>>,
}

pub(crate) struct UpgradePrepareSnapshot {
    pub(crate) sandboxes: Vec<UpgradeSandboxSnapshot>,
    pub(crate) location_entries: Vec<(LocationEntry, u64)>,
}

pub(crate) struct UpgradeSandboxCommitDelta {
    pub(crate) job_id: JobId,
    pub(crate) registration_gen: u64,
    pub(crate) environment_id: u32,
    pub(crate) mesh_ids: MeshSet,
    pub(crate) mesh_names: MeshNames,
    pub(crate) remaining_lease_ms: u64,
    pub(crate) sealed_state_token: Vec<u8>,
    pub(crate) shm_cursors: Option<(u64, u64)>,
}

pub(crate) struct UpgradeCommitSnapshot {
    pub(crate) sandboxes: Vec<UpgradeSandboxCommitDelta>,
    pub(crate) location_entries: Vec<(LocationEntry, u64)>,
}

fn schedule(st: &mut SwitchState, id: JobId, ready: &mut Vec<JobId>) {
    if let Some(sb) = st.sandboxes.get_mut(&id)
        && !sb.scheduled
    {
        sb.scheduled = true;
        ready.push(id);
    }
}

/// Dequeue up to `max` TX frames from `sb`, dropping them if its lease has expired.
fn dequeue_tx(
    sb: &LocalSandbox,
    max: usize,
    now: u64,
    fenced: &mut u64,
    out: &mut Vec<(JobId, Vec<NicFrame>)>,
) -> usize {
    let mut batch = Vec::new();
    let n = sb.nic.tx_dequeue_batch(&mut batch, max);
    if n == 0 {
        return 0;
    }
    if now >= sb.lease_deadline_ms {
        *fenced += n as u64;
    } else {
        out.push((sb.job_id, batch));
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::AtomicU32;

    use crate::address::{build_ipv6_udp_packet, format_sandbox_internal_name};
    use crate::dns::{
        DNS_TYPE_AAAA, InMemoryAliasDirectory, MockUpstreamResolver, build_dns_query,
    };
    use crate::nic::InMemoryNicPort;
    use crate::tunnel::UdpTunnelTransport;

    #[test]
    fn own_tunnel_edge_matches_mapped_ipv4_and_preserves_ipv6_zones() {
        let mut cfg = SwitchConfig::new(1, 1, [0; 32], [0; 32]);
        for (local, edge, own) in [
            ("[::ffff:127.0.0.1]:42", "127.0.0.1:42", true),
            ("127.0.0.1:42", "[::ffff:127.0.0.1]:42", true),
            ("[::ffff:127.0.0.1]:42", "127.0.0.1:43", false),
            ("[fe80::1%1]:42", "[fe80::1%2]:42", false),
        ] {
            let edge = edge.parse().unwrap();
            cfg.authenticated_edges = HashSet::from([edge]);
            let result = cfg.validate_tunnel_addr(local.parse().unwrap());
            if own {
                assert!(matches!(result, Err(SwitchError::OwnTunnelEdge(e)) if e == edge));
            } else {
                result.unwrap();
            }
        }
    }

    struct CountingClock {
        now_ms: AtomicU64,
        reads: AtomicU64,
    }

    impl CountingClock {
        fn new(initial_ms: u64) -> Self {
            Self {
                now_ms: AtomicU64::new(initial_ms),
                reads: AtomicU64::new(0),
            }
        }

        fn reset_reads(&self) {
            self.reads.store(0, Ordering::Release);
        }

        fn reads(&self) -> u64 {
            self.reads.load(Ordering::Acquire)
        }
    }

    impl MonotonicClock for CountingClock {
        fn now_ms(&self) -> u64 {
            self.reads.fetch_add(1, Ordering::AcqRel);
            self.now_ms.load(Ordering::Acquire)
        }
    }

    /// LocationLookup that returns `Pending` on the first lookup of `panic_id` and panics on the
    /// second lookup (at release time), while returning `Pending` for all other IDs.
    struct PanicOnSecondLookup {
        panic_id: JobId,
        calls: AtomicU32,
    }

    impl PanicOnSecondLookup {
        fn new(panic_id: JobId) -> Self {
            Self {
                panic_id,
                calls: AtomicU32::new(0),
            }
        }
    }

    impl LocationLookup for PanicOnSecondLookup {
        fn lookup(&self, _job_id: JobId) -> Option<LocationEntry> {
            None
        }

        fn lookup_or_pending(&self, job_id: JobId) -> LocationAnswer {
            if job_id == self.panic_id {
                let n = self.calls.fetch_add(1, Ordering::AcqRel);
                if n == 1 {
                    panic!("simulated lookup panic on release of {job_id:?}");
                }
            }
            LocationAnswer::Pending
        }
    }

    fn test_switch(
        mut cfg: SwitchConfig,
        locations: Arc<dyn LocationLookup>,
        clock: Arc<dyn MonotonicClock>,
    ) -> Switch {
        cfg.tunnel_crypto.intra_region_key = Some([0x22; 32]);
        let transport =
            UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind test tunnel");
        Switch::new(
            cfg,
            Arc::new(transport),
            locations,
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock,
            None,
        )
        .expect("Switch::new")
    }

    fn assert_hold_accounting(sw: &Switch) {
        let st = sw.stats();
        let held_now = sw.held_location_frame_count() as u64;
        assert_eq!(
            st.location_held_frames,
            held_now
                + st.location_hold_released
                + st.location_hold_expired_drops
                + st.location_hold_unregister_drops
                + st.location_miss_drops
                + st.cross_tenant_drops
                + st.lease_fenced_drops
                + st.rate_limited_drops,
        );
    }

    #[test]
    fn idle_hold_path_reads_clock_zero_times() {
        let clock = Arc::new(CountingClock::new(1_000));
        let sw = test_switch(
            SwitchConfig::new(1, 1, [0x33; 32], [0x44; 32]),
            Arc::new(crate::location::InMemoryLocationDirectory::new()),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );

        // Drain any initial state and reset the clock counter.
        assert_eq!(sw.process_location_holds(), 0);
        clock.reset_reads();

        // With nothing held and no settle recorded, process_location_holds and next_hold_wait
        // perform zero clock reads over 1,000 idle calls.
        for _ in 0..1_000 {
            assert_eq!(sw.process_location_holds(), 0);
            assert_eq!(sw.next_hold_wait(), None);
        }
        assert_eq!(clock.reads(), 0);

        // Even after an unheld settle arrives, draining it with nothing held reads the clock 0
        // times.
        sw.on_location_settled(JobId::new(1, 999));
        assert_eq!(sw.settled_location_count(), 1);
        assert_eq!(sw.process_location_holds(), 0);
        assert_eq!(sw.settled_location_count(), 0);
        assert_eq!(clock.reads(), 0);

        // Over 1,000 idle poll_once calls, poll_sandbox_tx and poll_tunnel_rx each read the clock
        // once (2,000 total); process_location_holds adds 0 reads.
        for _ in 0..1_000 {
            assert_eq!(sw.poll_once(), 0);
        }
        assert_eq!(clock.reads(), 2_000);
    }

    #[test]
    fn panic_during_release_lookup_cleans_up_checked_out_item() {
        for is_udp_dns in [false, true] {
            let clock = Arc::new(ManualClock::new(1_000));
            let dst_panic = JobId::new(1, 501);
            let dst_later = JobId::new(1, 502);
            let locations = Arc::new(PanicOnSecondLookup::new(dst_panic));

            let mut cfg = SwitchConfig::new(1, 1, [0x33; 32], [0x44; 32]);
            cfg.location_hold_ms = 500;
            cfg.location_hold_frames_per_sandbox = 2;
            let sw = test_switch(
                cfg,
                locations,
                Arc::clone(&clock) as Arc<dyn MonotonicClock>,
            );

            let src_id = JobId::new(1, 500);
            let (port, warden) = InMemoryNicPort::pair(32);
            let ip_src = sw
                .register_sandbox(SandboxRegistration {
                    job_id: src_id,
                    tenant_id: 1,
                    network_id: 42,
                    epoch: PlacementEpoch(1),
                    lease_deadline_ms: u64::MAX,
                    egress_blocks: Vec::new(),
                    dedicated_ingress_ips: Vec::new(),
                    egress_policy: EgressPolicy::deny_all(),
                    rate_limits: crate::ratelimit::RateLimits::UNLIMITED,
                    nic: Arc::new(port),
                    imported_state: None,
                })
                .expect("register src");

            // Item 1 (will panic at release) arrives at t = 1_000 -> deadline = 1_500.
            let ip_panic = sw.address_config().sandbox_ipv6(dst_panic);
            let ip_later = sw.address_config().sandbox_ipv6(dst_later);
            if is_udp_dns {
                let q = build_dns_query(1, &format_sandbox_internal_name(dst_panic), DNS_TYPE_AAAA);
                let pkt =
                    build_ipv6_udp_packet(ip_src, sw.address_config().dns_ipv6, 40_001, 53, &q);
                warden.tx_send(NicFrame::new_ip(pkt)).unwrap();
            } else {
                let pkt = build_ipv6_udp_packet(ip_src, ip_panic, 40_001, 50_001, b"panic-item");
                warden.tx_send(NicFrame::new_ip(pkt)).unwrap();
            }
            assert_eq!(sw.poll_once(), 1);
            assert_eq!(sw.held_location_frame_count(), 1);
            assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(500)));

            // Item 2 arrives at t = 1_200 -> deadline = 1_700.
            clock.set_ms(1_200);
            let pkt2 = build_ipv6_udp_packet(ip_src, ip_later, 40_002, 50_002, b"later-item");
            warden.tx_send(NicFrame::new_ip(pkt2)).unwrap();
            assert_eq!(sw.poll_once(), 1);
            assert_eq!(sw.held_location_frame_count(), 2);

            // Settle dst_panic and catch the panic thrown inside poll_once's release lookup.
            sw.on_location_settled(dst_panic);
            let res = catch_unwind(AssertUnwindSafe(|| sw.poll_once()));
            assert!(
                res.is_err(),
                "expected release lookup panic (dns={is_udp_dns})"
            );

            // CheckedOutHoldGuard must have unlinked and finished item 1, counted it, freed its
            // slot/budget, and re-synced earliest_hold_deadline_ms to item 2 (1_700).
            assert_eq!(sw.held_location_frame_count(), 1);
            assert_eq!(sw.stats().location_hold_unregister_drops, 1);
            assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(500)));

            // At item 1's old deadline (1_500), next_hold_wait is 200 ms (NOT zero!), and item 2
            // stays held.
            clock.set_ms(1_500);
            assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(200)));
            assert_eq!(sw.poll_once(), 0);
            assert_eq!(sw.held_location_frame_count(), 1);

            // At item 2's deadline (1_700), item 2 expires cleanly and next_hold_wait becomes None.
            clock.set_ms(1_700);
            assert_eq!(sw.next_hold_wait(), Some(Duration::ZERO));
            assert_eq!(sw.poll_once(), 1);
            assert_eq!(sw.held_location_frame_count(), 0);
            assert_eq!(sw.next_hold_wait(), None);
            assert_eq!(sw.stats().location_hold_expired_drops, 1);
            assert_hold_accounting(&sw);
        }
    }

    #[test]
    fn on_alias_settled_normalizes_and_ignores_invalid_aliases() {
        let clock = Arc::new(ManualClock::new(1_000));
        let sw = test_switch(
            SwitchConfig::new(1, 1, [0x33; 32], [0x44; 32]),
            Arc::new(crate::location::InMemoryLocationDirectory::new()),
            clock,
        );

        let overlong = "a".repeat(64);
        for bad in ["", ".", "db..", "a.b", " db", "db ", "db\n", &overlong] {
            sw.on_alias_settled(42, bad);
        }
        assert_eq!(sw.settled_location_count(), 0);

        sw.on_alias_settled(42, "DB.");
        sw.on_alias_settled(42, "db");
        assert_eq!(sw.settled_location_count(), 1);
        assert_eq!(sw.process_location_holds(), 0);
        assert_eq!(sw.settled_location_count(), 0);
    }

    #[test]
    fn panic_during_alias_release_lookup_cleans_up_checked_out_item() {
        struct PanicOnSecondAliasLookup {
            calls: AtomicU64,
        }
        impl AliasDirectory for PanicOnSecondAliasLookup {
            fn resolve_alias(
                &self,
                _tenant_id: TenantId,
                _environment_id: u32,
                _network_id: u64,
                _alias: &str,
            ) -> Option<JobId> {
                None
            }
            fn resolve_alias_or_pending(
                &self,
                _tenant_id: TenantId,
                _environment_id: u32,
                _network_id: u64,
                _alias: &str,
                _requester: JobId,
            ) -> crate::api_alias::AliasAnswer {
                if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    crate::api_alias::AliasAnswer::Pending
                } else {
                    panic!("simulated alias release lookup panic");
                }
            }
        }

        let clock = Arc::new(ManualClock::new(1_000));
        let dst_later = JobId::new(1, 502);
        let locations = Arc::new(PanicOnSecondLookup::new(JobId::new(1, 999)));
        let aliases = Arc::new(PanicOnSecondAliasLookup {
            calls: AtomicU64::new(0),
        });

        let mut cfg = SwitchConfig::new(1, 1, [0x33; 32], [0x44; 32]);
        cfg.location_hold_ms = 500;
        cfg.location_hold_frames_per_sandbox = 2;
        let sw = Switch::new(
            cfg,
            Arc::new(
                crate::tunnel::UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap())
                    .expect("bind"),
            ),
            locations,
            aliases,
            Arc::new(crate::dns::MockUpstreamResolver::new()),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
            None,
        )
        .expect("Switch::new");

        let src_id = JobId::new(1, 500);
        let (port, warden) = InMemoryNicPort::pair(32);
        let ip_src = sw
            .register_sandbox(SandboxRegistration {
                job_id: src_id,
                tenant_id: 1,
                network_id: 42,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: crate::ratelimit::RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .expect("register src");

        // Item 1 (cold alias, panics on release) arrives at t = 1_000 -> deadline = 1_500.
        let q = build_dns_query(1, "boom.rvisor.internal", DNS_TYPE_AAAA);
        let pkt = build_ipv6_udp_packet(ip_src, sw.address_config().dns_ipv6, 40_001, 53, &q);
        warden.tx_send(NicFrame::new_ip(pkt)).unwrap();
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 1);
        assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(500)));

        // Item 2 arrives at t = 1_200 -> deadline = 1_700.
        clock.set_ms(1_200);
        let ip_later = sw.address_config().sandbox_ipv6(dst_later);
        let pkt2 = build_ipv6_udp_packet(ip_src, ip_later, 40_002, 50_002, b"later-item");
        warden.tx_send(NicFrame::new_ip(pkt2)).unwrap();
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 2);

        // Settle alias and catch the panic thrown inside poll_once's release lookup.
        sw.on_alias_settled(42, "BOOM.");
        let res = catch_unwind(AssertUnwindSafe(|| sw.poll_once()));
        assert!(res.is_err(), "expected alias release lookup panic");

        // CheckedOutHoldGuard must have unlinked and finished item 1, counted it, and re-synced
        // earliest_hold_deadline_ms to item 2 (1_700).
        assert_eq!(sw.held_location_frame_count(), 1);
        assert_eq!(sw.stats().location_hold_unregister_drops, 1);
        assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(500)));

        clock.set_ms(1_500);
        assert_eq!(sw.next_hold_wait(), Some(Duration::from_millis(200)));
        assert_eq!(sw.poll_once(), 0);
        assert_eq!(sw.held_location_frame_count(), 1);

        clock.set_ms(1_700);
        assert_eq!(sw.next_hold_wait(), Some(Duration::ZERO));
        assert_eq!(sw.poll_once(), 1);
        assert_eq!(sw.held_location_frame_count(), 0);
        assert_eq!(sw.next_hold_wait(), None);
        assert_eq!(sw.stats().location_hold_expired_drops, 1);
        assert_hold_accounting(&sw);
    }
}
