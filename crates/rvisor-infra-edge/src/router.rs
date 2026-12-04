//! T7a Stateless L3/L4 Edge Router and L10 Cross-Region Hairpin Relay.
//!
//! Forwarding path holds **zero per-flow state**:
//! - Dedicated public IPv4/IPv6 ingress maps `dst_ip -> JobId -> SandboxLocation`
//!   and forwards all fragments cleanly.
//! - Shared-IPv4 egress return maps `(dst_ipv4, dst_port / icmp_id)` and ICMPv4
//!   error quoted inner `(inner_src_ip, inner_src_port / inner_icmp_id)` through
//!   port-block ownership to `JobId -> SandboxLocation`, deterministically
//!   dropping non-first IPv4 fragments (`fragment_offset > 0`).
//! - Cold cache misses hold packets briefly (bounded count and TTL) while lookups
//!   resolve so the first reply of a flow avoids a TCP RTO.
//! - Monotonic `PlacementEpoch` fencing, immediate `Moved` / `UnknownSandbox`
//!   handling, and `on_worker_departed` membership eviction prevent routing loops
//!   and blackholes.
//! - Cross-region hairpin relay (L10) encapsulates return and outbound traffic
//!   for sandboxes running in another region inside RFC 8439 ChaCha20-Poly1305
//!   authenticated and encrypted inter-region UDP frames with anti-replay windows.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use rustix::net::sockopt;
use rustix::net::{AddressFamily, RecvFlags, SocketType, ipproto};
use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};

use crate::blackout::{
    BlackoutAction, BlackoutCounters, BlackoutCountersSnapshot, BlackoutError,
    DEFAULT_DATA_PREFIX_48, JobIdRegionPartition, PeerRegistrationError, RegionHealthRecord,
    RegionHealthTracker, RegionStatusEvent, RegionTransition, derive_sandbox_ipv6,
    extract_home_region_from_any_prefix, extract_job_id_from_ipv6,
};
use crate::control_stream::{DEFAULT_CONTROL_PREFIX_48, extract_sandbox_from_control_ipv6};
use crate::crypto::{RelaySubkey, ReplayWindow, derive_relay_subkey};
use crate::packet::{Ipv4TransportInfo, ParsedPacket, parse_ip_packet};
use crate::tunnel::{
    HairpinEnvelopeMeta, IntraRegionFrameError, MovedPayload, RelayEnvelopePrefix, TunnelFlags,
    TunnelHeader, TunnelMessageType, decode_intra_region_frame, encode_intra_region_frame_into,
    open_relay_payload, peek_hairpin_meta, seal_hairpin_frame,
};

/// Authoritative location of a running sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxLocation {
    pub job_id: JobId,
    pub worker_id: WorkerId,
    pub worker_addr: SocketAddr,
    pub epoch: PlacementEpoch,
    pub network_id: u64,
    pub region_id: u16,
}

/// Result of querying a pluggable lookup backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LookupResult<T> {
    /// Mapping resolved synchronously.
    Found(T),
    /// Mapping does not exist.
    NotFound,
    /// Lookup is cold / in flight; hold packet briefly and retry.
    Pending,
}

/// Pluggable directory mapping dedicated public IPs (IPv4 or IPv6) to `JobId`.
pub trait DedicatedIpLookup: Send + Sync {
    fn lookup_dedicated_ip(&self, ip: IpAddr) -> LookupResult<JobId>;
}

/// Pluggable directory mapping shared egress `(public_ipv4, port_or_icmp_id)` to `JobId`.
pub trait PortBlockLookup: Send + Sync {
    fn lookup_port_block(&self, public_ip: Ipv4Addr, port: u16) -> LookupResult<JobId>;
}

/// Pluggable directory mapping `JobId` to its current [`SandboxLocation`].
pub trait LocationLookup: Send + Sync {
    fn lookup_location(&self, job_id: JobId) -> LookupResult<SandboxLocation>;
}

/// Configuration for a remote region's L10 encrypted hairpin peer edge.
#[derive(Clone, Debug)]
pub struct RemoteRegionPeer {
    pub region_id: u16,
    pub peer_edge_addr: SocketAddr,
    pub key_id: u16,
    /// 32-byte ChaCha20-Poly1305 key used when sending from this region to `region_id`.
    pub tx_key: [u8; 32],
    /// 32-byte ChaCha20-Poly1305 key used when receiving from `region_id`.
    pub rx_key: [u8; 32],
}

/// Default `SO_RCVBUF` / `SO_SNDBUF` size requested on [`EdgeUdpNode`] UDP sockets (`4 MiB`).
///
/// Linux's default `net.core.rmem_default` (`~212 KiB`) overflows under multi-megabyte
/// autotuned TCP bursts (`TcpConfig::default()` scales up to `4 MiB`), causing silent
/// kernel UDP datagram drops (`Udp: RcvbufErrors`) and TCP retransmission storms.
pub const DEFAULT_UDP_SOCKET_BUF_BYTES: usize = 4 * 1024 * 1024;

/// Default [`EdgeRouterConfig::tunnel_rx_batch`]; see `BENCHMARKS.md` section 11.
pub const DEFAULT_TUNNEL_RX_BATCH: usize = 32;

/// Default [`EdgeRouterConfig::tunnel_rx_threads`]; see `BENCHMARKS.md` section 11.
pub const DEFAULT_TUNNEL_RX_THREADS: usize = 1;

const RX_SLOT: usize = 65_536;

/// Best-effort configuration of `SO_RCVBUF` and `SO_SNDBUF` on a standard [`UdpSocket`].
///
/// Requests `recv_bytes` and `send_bytes` (when non-zero) via [`rustix::net::sockopt`].
/// Never fails socket creation if the kernel clamps or rejects large buffer sizes
/// (for example inside restricted containers). On platforms that return `ENOBUFS`
/// instead of clamping, steps down by halves down to `256 KiB` so the socket still
/// claims the largest buffer the kernel permits.
///
/// Returns the kernel-reported `(effective_recv_bytes, effective_send_bytes)`
/// (or `0` if querying an option fails).
pub fn configure_udp_socket_buffers(
    sock: &UdpSocket,
    recv_bytes: usize,
    send_bytes: usize,
) -> (usize, usize) {
    apply_udp_buf_best_effort(recv_bytes, |sz| {
        sockopt::set_socket_recv_buffer_size(sock, sz).map_err(io::Error::from)
    });
    apply_udp_buf_best_effort(send_bytes, |sz| {
        sockopt::set_socket_send_buffer_size(sock, sz).map_err(io::Error::from)
    });
    let effective_recv = sockopt::socket_recv_buffer_size(sock).unwrap_or(0);
    let effective_send = sockopt::socket_send_buffer_size(sock).unwrap_or(0);
    (effective_recv, effective_send)
}

fn apply_udp_buf_best_effort(target: usize, mut apply: impl FnMut(usize) -> io::Result<()>) {
    let mut size = target.min(i32::MAX as usize);
    while size > 0 {
        if apply(size).is_ok() {
            return;
        }
        let next = size / 2;
        if next < 256 * 1024 {
            break;
        }
        size = next;
    }
}

/// Default `/48` ULA prefix for regional edge ingress addresses (`fd00:7276:0003::/48`).
pub const DEFAULT_EDGE_INGRESS_PREFIX_48: [u8; 6] = [0xfd, 0x00, 0x72, 0x76, 0x00, 0x03];

/// Configuration knobs for [`EdgeRouter`].
#[derive(Clone, Debug)]
pub struct EdgeRouterConfig {
    /// Region identifier owned by this edge router.
    pub local_region_id: u16,
    /// Shared egress public IPv4 addresses owned by this region.
    pub shared_egress_ips: HashSet<Ipv4Addr>,
    /// Dedicated public IP addresses owned by this region (used for L10 outbound source validation).
    pub local_dedicated_ips: HashSet<IpAddr>,
    /// Map from remote public IPs to their origin `region_id` (used on remote edges for L10 outbound hairpin).
    pub remote_public_ip_regions: HashMap<IpAddr, u16>,
    /// Start of egress port block range (default `1024`).
    pub port_block_start: u16,
    /// Size of each egress port block in ports (default `64`).
    pub port_block_size: u16,
    /// TTL for cached `SandboxLocation` and binding entries.
    pub cache_ttl: Duration,
    /// Maximum packets held per cold-lookup key.
    pub max_held_per_key: usize,
    /// Global cap on simultaneously held packets across all cold keys.
    pub max_total_held: usize,
    /// Maximum time a packet is held waiting for a cold lookup before dropping.
    pub hold_ttl: Duration,
    /// Dedicated `/48` IPv6 prefix for sandbox data-plane packets (`fd00:7276:0000::/48`).
    pub data_prefix_48: [u8; 6],
    /// Dedicated `/48` IPv6 prefix for control-endpoint packets (`fd00:7276:0001::/48`).
    pub control_prefix_48: [u8; 6],
    /// Dedicated `/48` IPv6 prefix for edge-initiated ingress connections (`fd00:7276:0003::/48`).
    pub edge_ingress_prefix_48: [u8; 6],
    /// This edge instance's own IPv6 address inside `edge_ingress_prefix_48` for opening
    /// connections to sandboxes via TUN; `None` disables edge-ingress routing.
    pub edge_ingress_addr: Option<Ipv6Addr>,
    /// Bit partition of the 16-bit `JobId::shard` into `(region_id, local_shard)` for `O(1)` home-region hints.
    pub job_id_region_partition: JobIdRegionPartition,
    /// Optional HMAC-SHA256 key derived by [`crate::tunnel::intra_region_mac_key`]
    /// for same-region authentication between the edge and worker switches.
    pub intra_region_key: Option<[u8; 32]>,
    /// Requested `SO_RCVBUF` size in bytes for [`EdgeUdpNode`] UDP sockets
    /// (default [`DEFAULT_UDP_SOCKET_BUF_BYTES`], `4 MiB`; `0` preserves the OS default).
    pub udp_recv_buf_bytes: usize,
    /// Requested `SO_SNDBUF` size in bytes for [`EdgeUdpNode`] UDP sockets
    /// (default [`DEFAULT_UDP_SOCKET_BUF_BYTES`], `4 MiB`; `0` preserves the OS default).
    pub udp_send_buf_bytes: usize,
    /// Most datagrams an [`EdgeUdpNode`] tunnel reactor takes per wake-up: one blocking
    /// receive, then non-blocking ones until the socket is empty or this many are in hand,
    /// then their sends back to back (default [`DEFAULT_TUNNEL_RX_BATCH`]; `1` is one receive
    /// and one send per datagram).
    pub tunnel_rx_batch: usize,
    /// Tunnel reactor threads (default [`DEFAULT_TUNNEL_RX_THREADS`], `1`: the tunnel port stays
    /// exclusive). Above `1`, each reactor gets its own socket in one `SO_REUSEPORT` group on
    /// the tunnel port, so the kernel spreads worker switches (one flow each) across them and
    /// every flow keeps its order. Any other process under the same effective uid can then
    /// join the group and take a share of worker flows, so only raise this when the edge runs
    /// under a uid of its own.
    pub tunnel_rx_threads: usize,
    /// Turn on `UDP_GRO` on the tunnel sockets (Linux; default on, `BENCHMARKS.md` section 14):
    /// the kernel hands a reactor several datagrams of one flow and one size per receive, and
    /// each is still verified on its own. Where the kernel refuses the option the reactor
    /// receives one datagram at a time.
    pub tunnel_rx_gro: bool,
    /// Send each batch's internet-bound packets to the internet egress peer as runs of equal
    /// size with `UDP_SEGMENT` (Linux; default on, `BENCHMARKS.md` section 14), one `sendmsg`
    /// per run instead of one per packet; where the kernel refuses, one send per packet.
    pub internet_tx_gso: bool,
}

impl Default for EdgeRouterConfig {
    fn default() -> Self {
        Self {
            local_region_id: 1,
            shared_egress_ips: HashSet::new(),
            local_dedicated_ips: HashSet::new(),
            remote_public_ip_regions: HashMap::new(),
            port_block_start: 1024,
            port_block_size: 64,
            cache_ttl: Duration::from_secs(30),
            max_held_per_key: 16,
            max_total_held: 4096,
            hold_ttl: Duration::from_millis(50),
            data_prefix_48: DEFAULT_DATA_PREFIX_48,
            control_prefix_48: DEFAULT_CONTROL_PREFIX_48,
            edge_ingress_prefix_48: DEFAULT_EDGE_INGRESS_PREFIX_48,
            edge_ingress_addr: None,
            job_id_region_partition: JobIdRegionPartition::DEFAULT,
            intra_region_key: None,
            udp_recv_buf_bytes: DEFAULT_UDP_SOCKET_BUF_BYTES,
            udp_send_buf_bytes: DEFAULT_UDP_SOCKET_BUF_BYTES,
            tunnel_rx_batch: DEFAULT_TUNNEL_RX_BATCH,
            tunnel_rx_threads: DEFAULT_TUNNEL_RX_THREADS,
            tunnel_rx_gro: true,
            internet_tx_gso: true,
        }
    }
}

impl EdgeRouterConfig {
    /// Validate that data, control, and edge-ingress prefixes are pairwise distinct, and that
    /// `edge_ingress_addr` (when set) falls inside `edge_ingress_prefix_48`.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.data_prefix_48 == self.control_prefix_48 {
            return Err("data_prefix_48 and control_prefix_48 must be distinct /48 prefixes");
        }
        if self.data_prefix_48 == self.edge_ingress_prefix_48 {
            return Err("data_prefix_48 and edge_ingress_prefix_48 must be distinct /48 prefixes");
        }
        if self.control_prefix_48 == self.edge_ingress_prefix_48 {
            return Err(
                "control_prefix_48 and edge_ingress_prefix_48 must be distinct /48 prefixes",
            );
        }
        if let Some(addr) = self.edge_ingress_addr
            && addr.octets()[..6] != self.edge_ingress_prefix_48
        {
            return Err("edge_ingress_addr must belong to edge_ingress_prefix_48");
        }
        Ok(())
    }
}

/// Reason a packet was dropped by the edge router.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DropReason {
    MalformedPacket,
    NonFirstFragmentOnSharedEgressIp,
    IcmpQuotedSourceMismatch,
    UnsupportedSharedEgressTransport,
    DedicatedIpNotFound,
    PortBlockNotFound,
    LocationNotFound,
    HoldQueueFull,
    HoldTimeout,
    UnknownRemoteRegion,
    HairpinAuthFailed,
    HairpinReplayRejected,
    HairpinSourceNotOwned,
    IntraRegionAuthFailed,
    InvalidControlAddress,
    InvalidEdgeIngressSource,
    InvalidEdgeIngressReply,
    EdgeIngressRemoteRegion,
    StaleEpoch,
    InvalidTunnelFrame,
    RegionBlackedOut,
}

/// Key identifying a cold lookup currently holding packets.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum HoldKey {
    DedicatedIp(IpAddr),
    PortBlock { ip: Ipv4Addr, block_index: u16 },
    SandboxLocation(JobId),
}

/// Action returned by [`EdgeRouter::route_internet_packet`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RouteAction {
    /// Forward encapsulated `Data` tunnel frame to a local worker switch.
    ForwardToWorker {
        worker_id: WorkerId,
        worker_addr: SocketAddr,
        job_id: JobId,
        epoch: PlacementEpoch,
        frame: Vec<u8>,
    },
    /// Forward L10 encrypted `HairpinEncap` frame to a remote region's edge.
    HairpinToRegion {
        target_region_id: u16,
        peer_edge_addr: SocketAddr,
        job_id: JobId,
        epoch: PlacementEpoch,
        frame: Vec<u8>,
    },
    /// Packet held briefly while cold lookup completes.
    Held { key: HoldKey },
    /// Packet dropped.
    Dropped(DropReason),
}

/// Zero-allocation result returned by [`EdgeRouter::route_internet_packet_fast`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FastRouteOutcome {
    ForwardToWorker {
        worker_id: WorkerId,
        worker_addr: SocketAddr,
        job_id: JobId,
        epoch: PlacementEpoch,
    },
    HairpinToRegion {
        target_region_id: u16,
        peer_edge_addr: SocketAddr,
        job_id: JobId,
        epoch: PlacementEpoch,
    },
    Held(HoldKey),
    Dropped(DropReason),
}

/// Result of handling a UDP datagram received from a worker switch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerControlAction {
    /// Cache was updated from a `Moved` notification.
    MovedApplied {
        job_id: JobId,
        new_worker_id: WorkerId,
        new_epoch: PlacementEpoch,
        released_actions: Vec<RouteAction>,
    },
    /// Cache entry was evicted due to `UnknownSandbox`.
    UnknownSandboxEvicted { job_id: JobId },
    /// Stale `Moved` / `UnknownSandbox` notification was ignored.
    IgnoredStaleEpoch,
    /// Outbound packet from a local worker whose source IP belongs to this region: emit to internet.
    EmitToInternet { payload: Vec<u8> },
    /// Verified reply from a local worker for an edge-initiated ingress connection: write to TUN.
    EmitEdgeIngressReply { payload: Vec<u8> },
    /// Outbound packet from a local worker stamped with another region's public IP: hairpin via L10.
    HairpinToOriginRegion {
        origin_region_id: u16,
        peer_edge_addr: SocketAddr,
        job_id: JobId,
        frame: Vec<u8>,
    },
    /// Invalid or rejected frame.
    Dropped(DropReason),
}

/// Result of handling a UDP datagram received on the L10 inter-region socket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InterRegionAction {
    /// Decrypted return traffic routed to a local worker switch.
    ForwardToWorker {
        worker_id: WorkerId,
        worker_addr: SocketAddr,
        job_id: JobId,
        epoch: PlacementEpoch,
        frame: Vec<u8>,
    },
    /// Decrypted return traffic held briefly pending local location lookup.
    Held { key: HoldKey },
    /// Decrypted outbound reply stamped with our region's public IP: emit to internet.
    EmitToInternet { payload: Vec<u8> },
    /// Rejected due to auth failure, replay, stale epoch, or invalid source IP.
    Dropped(DropReason),
}

/// Counters exposed by [`EdgeRouter`] for observability and verification.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EdgeRouterMetrics {
    pub dedicated_ingress_routed: u64,
    pub dedicated_fragments_forwarded: u64,
    pub egress_returns_routed: u64,
    pub icmp_errors_routed: u64,
    pub non_first_fragments_dropped: u64,
    pub packets_held: u64,
    pub held_packets_delivered: u64,
    pub hold_overflow_drops: u64,
    pub hold_timeout_drops: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub moved_updates_applied: u64,
    pub unknown_sandbox_evictions: u64,
    pub worker_departure_evictions: u64,
    pub stale_epochs_rejected: u64,
    pub hairpin_return_sent: u64,
    pub hairpin_return_received: u64,
    pub hairpin_outbound_sent: u64,
    pub hairpin_outbound_emitted: u64,
    pub hairpin_auth_failures: u64,
    pub hairpin_replay_rejects: u64,
    pub malformed_packets_dropped: u64,
    pub blackout_fenced_packets: u64,
    pub blackout_evicted_routes: u64,
    pub blackout_relay_drops: u64,
    pub edge_ingress_routed: u64,
    pub edge_ingress_source_drops: u64,
    pub edge_ingress_remote_region_drops: u64,
    pub edge_ingress_replies_accepted: u64,
    pub edge_ingress_reply_drops: u64,
}

#[derive(Clone, Debug)]
struct CachedBinding<T> {
    value: T,
    expires_at: Instant,
}

#[derive(Clone, Debug)]
struct CachedLocation {
    location: SandboxLocation,
    expires_at: Instant,
}

#[derive(Clone, Debug)]
struct HeldPacket {
    raw_packet: Vec<u8>,
    received_at: Instant,
    flags: TunnelFlags,
    /// Used when already decrypted from an L10 hairpin return frame.
    pre_resolved_sandbox: Option<JobId>,
}

struct PeerState {
    peer: RemoteRegionPeer,
    tx: RelaySender,
    rx: RxWindows,
}

const RELAY_SEQ_LIMIT: u64 = u64::MAX - (1 << 32);

fn relay_sequence_seed(clock_ns: u128) -> u64 {
    clock_ns.clamp(1, u128::from(RELAY_SEQ_LIMIT / 2)) as u64
}

struct RelaySender {
    sender: [u8; 16],
    subkey: RelaySubkey,
    seq: u64,
}

impl RelaySender {
    fn new(local_region_id: u16, peer: &RemoteRegionPeer) -> Self {
        let mut sender = [0; 16];
        SystemRandom::new()
            .fill(&mut sender)
            .expect("system CSPRNG unavailable");
        let clock_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            sender,
            subkey: derive_relay_subkey(
                &peer.tx_key,
                local_region_id,
                peer.region_id,
                peer.key_id,
                &sender,
            ),
            seq: relay_sequence_seed(clock_ns),
        }
    }
}

/// Maximum live replay windows for one source region.
pub const MAX_RX_SENDERS_PER_REGION: usize = 64;

/// Maximum retired sender identities for one source region.
pub const MAX_RETIRED_SENDERS_PER_REGION: usize = 4096;

#[cfg_attr(test, derive(Clone, PartialEq))]
struct SenderWindow {
    subkey: RelaySubkey,
    window: ReplayWindow,
    floor: u64,
    top: u64,
    last_accept: u64,
}

/// Replay state for one source region and receive key. The 64 live senders each have a
/// subkey and window. The least recently accepted sender retires with its highest delivered
/// sequence and can return only above it. Once 4,096 retired identities are remembered,
/// dropping one raises the floor for unknown senders to at least its top. Each live window
/// retains its admission floor, so eviction cannot admit a duplicate during the key's lifetime.
/// A restarted sender has a fresh identity, subkey and window. Old frames still face the old
/// identity's bounds. Rotating the key ID or receive key clears this state and retires the
/// previous key pair permanently for this router instance.
/// A receiver restart loses the windows, so a captured frame under a key still in use can be delivered again.
#[derive(Default)]
#[cfg_attr(test, derive(Clone, PartialEq))]
struct RxWindows {
    live: HashMap<[u8; 16], SenderWindow>,
    retired: HashMap<[u8; 16], u64>,
    floor: u64,
    clock: u64,
}

impl RxWindows {
    fn open(
        &mut self,
        frame: &[u8],
        meta: &HairpinEnvelopeMeta,
        regional_key: &[u8; 32],
    ) -> Result<Vec<u8>, DropReason> {
        let sender = meta.sender;
        let seq = meta.seq;
        let (live, plaintext) = if let Some(live) = self.live.get_mut(&sender) {
            if seq <= live.floor || !live.window.check(seq) {
                return Err(DropReason::HairpinReplayRejected);
            }
            let plaintext = open_relay_payload(frame, meta, &live.subkey)
                .map_err(|_| DropReason::HairpinAuthFailed)?;
            (live, plaintext)
        } else {
            let floor = self.retired.get(&sender).copied().unwrap_or(self.floor);
            if seq <= floor {
                return Err(DropReason::HairpinReplayRejected);
            }
            let subkey = derive_relay_subkey(
                regional_key,
                meta.header.src_region_id,
                meta.header.dst_region_id,
                meta.key_id,
                &sender,
            );
            let plaintext = open_relay_payload(frame, meta, &subkey)
                .map_err(|_| DropReason::HairpinAuthFailed)?;
            self.retired.remove(&sender);
            if self.live.len() >= MAX_RX_SENDERS_PER_REGION {
                self.retire_least_recent();
            }
            let live = self.live.entry(sender).or_insert(SenderWindow {
                subkey,
                window: ReplayWindow::new(),
                floor,
                top: floor,
                last_accept: 0,
            });
            (live, plaintext)
        };
        let accepted = live.window.accept(seq);
        debug_assert!(accepted);
        self.clock += 1;
        live.top = live.top.max(seq);
        live.last_accept = self.clock;
        Ok(plaintext)
    }

    fn retire_least_recent(&mut self) {
        let Some(&sender) = self
            .live
            .iter()
            .min_by_key(|(_, s)| s.last_accept)
            .map(|(k, _)| k)
        else {
            return;
        };
        let top = self.live.remove(&sender).unwrap().top;
        self.retired.insert(sender, top);
        if self.retired.len() > MAX_RETIRED_SENDERS_PER_REGION
            && let Some((&old, &old_top)) = self.retired.iter().min_by_key(|(_, t)| **t)
        {
            self.retired.remove(&old);
            self.floor = self.floor.max(old_top);
        }
    }
}

impl PeerState {
    fn new(local_region_id: u16, peer: RemoteRegionPeer) -> Self {
        Self {
            tx: RelaySender::new(local_region_id, &peer),
            peer,
            rx: RxWindows::default(),
        }
    }

    fn next_tx_prefix(&mut self, local_region_id: u16) -> RelayEnvelopePrefix {
        if self.tx.seq >= RELAY_SEQ_LIMIT {
            self.tx = RelaySender::new(local_region_id, &self.peer);
        }
        let seq = self.tx.seq;
        self.tx.seq += 1;
        RelayEnvelopePrefix {
            key_id: self.peer.key_id,
            sender: self.tx.sender,
            seq,
        }
    }
}

/// Stateless L3/L4 edge router with monotonic-epoch caching, cold-lookup hold,
/// membership eviction, and L10 authenticated cross-region hairpin relay.
pub struct EdgeRouter {
    config: EdgeRouterConfig,
    dedicated_lookup: Arc<dyn DedicatedIpLookup>,
    port_block_lookup: Arc<dyn PortBlockLookup>,
    location_lookup: Arc<dyn LocationLookup>,

    dedicated_cache: HashMap<IpAddr, CachedBinding<JobId>>,
    port_block_cache: HashMap<(Ipv4Addr, u16), CachedBinding<JobId>>,
    location_cache: HashMap<JobId, CachedLocation>,
    highest_seen_epoch: HashMap<JobId, PlacementEpoch>,
    worker_index: HashMap<WorkerId, HashSet<JobId>>,

    pending_holds: HashMap<HoldKey, VecDeque<HeldPacket>>,
    total_held: usize,

    region_peers: HashMap<u16, PeerState>,
    region_health: RegionHealthTracker,
    retired_region_keys: HashMap<u16, HashSet<(u16, [u8; 32])>>,
    retired_region_key_ids: HashMap<u16, HashSet<u16>>,
    blackout_counters: Arc<BlackoutCounters>,
    metrics: EdgeRouterMetrics,
}

impl EdgeRouter {
    /// Construct a new [`EdgeRouter`].
    pub fn new(
        config: EdgeRouterConfig,
        dedicated_lookup: Arc<dyn DedicatedIpLookup>,
        port_block_lookup: Arc<dyn PortBlockLookup>,
        location_lookup: Arc<dyn LocationLookup>,
    ) -> Self {
        Self {
            config,
            dedicated_lookup,
            port_block_lookup,
            location_lookup,
            dedicated_cache: HashMap::new(),
            port_block_cache: HashMap::new(),
            location_cache: HashMap::new(),
            highest_seen_epoch: HashMap::new(),
            worker_index: HashMap::new(),
            pending_holds: HashMap::new(),
            total_held: 0,
            region_peers: HashMap::new(),
            region_health: RegionHealthTracker::new(),
            retired_region_keys: HashMap::new(),
            retired_region_key_ids: HashMap::new(),
            blackout_counters: Arc::new(BlackoutCounters::new()),
            metrics: EdgeRouterMetrics::default(),
        }
    }

    /// Register or update a remote regional peer edge for L10 hairpin relay, enforcing
    /// blackout fencing and Pitfall #11 (a retired `(key_id, rx_key)` can never be re-registered).
    ///
    /// An unchanged transmit key and ID keep the sender identity and sequence. An unchanged
    /// receive key and ID keep the replay state. Rotating either retires the previous
    /// `(key_id, rx_key)` permanently and clears the receive replay windows.
    pub fn try_add_remote_region_peer(
        &mut self,
        peer: RemoteRegionPeer,
    ) -> Result<(), PeerRegistrationError> {
        if let Some(blackout_epoch) = self.region_health.active_blackout_epoch(peer.region_id) {
            return Err(PeerRegistrationError::RegionBlackedOut {
                region_id: peer.region_id,
                blackout_epoch,
            });
        }
        if self
            .retired_region_keys
            .get(&peer.region_id)
            .is_some_and(|retired| retired.contains(&(peer.key_id, peer.rx_key)))
        {
            return Err(PeerRegistrationError::RetiredKeyReused {
                region_id: peer.region_id,
                key_id: peer.key_id,
            });
        }
        match self.region_peers.get_mut(&peer.region_id) {
            Some(state) => {
                if state.peer.rx_key != peer.rx_key || state.peer.key_id != peer.key_id {
                    self.retired_region_keys
                        .entry(peer.region_id)
                        .or_default()
                        .insert((state.peer.key_id, state.peer.rx_key));
                    if state.peer.key_id != peer.key_id {
                        self.retired_region_key_ids
                            .entry(peer.region_id)
                            .or_default()
                            .insert(state.peer.key_id);
                    }
                    state.rx = RxWindows::default();
                }
                if state.peer.tx_key != peer.tx_key || state.peer.key_id != peer.key_id {
                    state.tx = RelaySender::new(self.config.local_region_id, &peer);
                }
                state.peer = peer;
            }
            None => {
                self.region_peers.insert(
                    peer.region_id,
                    PeerState::new(self.config.local_region_id, peer),
                );
            }
        }
        Ok(())
    }

    /// Register or update a remote regional peer edge for L10 hairpin relay. An update keeps
    /// the sender identity and sequence unless `tx_key` or `key_id` changed, and keeps the receive replay state unless `rx_key` or `key_id`
    /// changed (frames sealed under the old key no longer authenticate, so resetting is safe).
    /// A retired `(key_id, rx_key)` must never be registered again: its replay state is gone,
    /// so every frame captured under it would be accepted once more.
    ///
    /// Prefer [`Self::try_add_remote_region_peer`] when handling blackout recovery so rejected
    /// retired keys or blacked-out regions surface explicitly.
    pub fn add_remote_region_peer(&mut self, peer: RemoteRegionPeer) {
        let _ = self.try_add_remote_region_peer(peer);
    }

    /// Apply a control-plane [`RegionStatusEvent`] (`GET /v1/internal/regions/status` / `EventHub`).
    ///
    /// On [`crate::blackout::RegionState::Blackout`]:
    /// 1. Immediately evicts `event.region_id`'s outbound relay peer and permanently retires its
    ///    inbound `(key_id, rx_key)` pair so late or resurrected pre-blackout packets are dropped.
    /// 2. Immediately evicts all cached sandbox routes pointing to `event.region_id` while
    ///    preserving `highest_seen_epoch` so stale placements cannot repopulate the cache.
    /// 3. Fences `event.region_id` at `event.epoch` until a strictly higher-epoch recovery event
    ///    (`epoch > blackout_epoch`) arrives.
    pub fn apply_region_status(
        &mut self,
        event: RegionStatusEvent,
    ) -> Result<BlackoutAction, BlackoutError> {
        match self.region_health.apply(event)? {
            RegionTransition::EnteredBlackout {
                region_id, epoch, ..
            } => {
                let evicted_peer = if let Some(peer_state) = self.region_peers.remove(&region_id) {
                    self.retired_region_keys
                        .entry(region_id)
                        .or_default()
                        .insert((peer_state.peer.key_id, peer_state.peer.rx_key));
                    self.retired_region_key_ids
                        .entry(region_id)
                        .or_default()
                        .insert(peer_state.peer.key_id);
                    true
                } else {
                    false
                };

                let stale_entries: Vec<(JobId, WorkerId)> = self
                    .location_cache
                    .iter()
                    .filter(|(_, cached)| cached.location.region_id == region_id)
                    .map(|(&job_id, cached)| (job_id, cached.location.worker_id))
                    .collect();
                let evicted_routes = stale_entries.len();
                for (job_id, worker_id) in stale_entries {
                    self.location_cache.remove(&job_id);
                    if let Some(set) = self.worker_index.get_mut(&worker_id) {
                        set.remove(&job_id);
                        if set.is_empty() {
                            self.worker_index.remove(&worker_id);
                        }
                    }
                }
                if evicted_routes > 0 {
                    self.metrics.blackout_evicted_routes += evicted_routes as u64;
                    self.blackout_counters
                        .add_evicted_routes(evicted_routes as u64);
                }

                Ok(BlackoutAction::BlackoutApplied {
                    region_id,
                    epoch,
                    evicted_peer,
                    evicted_routes,
                })
            }
            RegionTransition::Recovered {
                region_id,
                new_state,
                epoch,
            } => Ok(BlackoutAction::Recovered {
                region_id,
                state: new_state,
                epoch,
            }),
            RegionTransition::Updated {
                region_id,
                new_state,
                epoch,
                ..
            } => Ok(BlackoutAction::Updated {
                region_id,
                state: new_state,
                epoch,
            }),
            RegionTransition::Unchanged {
                region_id,
                state,
                epoch,
            } => Ok(BlackoutAction::Unchanged {
                region_id,
                state,
                epoch,
            }),
        }
    }

    /// Return `true` if `region_id` is currently fenced in `RegionState::Blackout`.
    #[inline]
    pub fn is_region_blacked_out(&self, region_id: u16) -> bool {
        self.region_health.is_blacked_out(region_id)
    }

    /// Return the current tracked [`RegionHealthRecord`] for `region_id`, if any.
    #[inline]
    pub fn region_health(&self, region_id: u16) -> Option<RegionHealthRecord> {
        self.region_health.region_record(region_id)
    }

    /// Return a shared handle to the lock-free `Release`/`Acquire` blackout counters.
    pub fn blackout_counters(&self) -> Arc<BlackoutCounters> {
        Arc::clone(&self.blackout_counters)
    }

    /// Zero-allocation `O(1)` extraction of a destination sandbox IPv6's home `region_id` hint
    /// under either `config.data_prefix_48` or `config.control_prefix_48`.
    #[inline]
    pub const fn home_region_hint_for_ipv6(&self, addr: Ipv6Addr) -> Option<u16> {
        extract_home_region_from_any_prefix(
            self.config.data_prefix_48,
            self.config.control_prefix_48,
            self.config.job_id_region_partition,
            addr,
        )
    }

    /// Zero-allocation `O(1)` extraction of a [`JobId`]'s home `region_id` hint.
    #[inline]
    pub const fn home_region_hint_for_job(&self, job_id: JobId) -> u16 {
        self.config
            .job_id_region_partition
            .home_region_of_job(job_id)
    }

    /// Register a remote public IP as belonging to `origin_region_id` for L10 outbound hairpin.
    pub fn register_remote_public_ip(&mut self, ip: IpAddr, origin_region_id: u16) {
        self.config
            .remote_public_ip_regions
            .insert(ip, origin_region_id);
    }

    /// Return a snapshot of current metrics.
    pub fn metrics(&self) -> EdgeRouterMetrics {
        self.metrics.clone()
    }

    /// Return the local region ID.
    pub fn local_region_id(&self) -> u16 {
        self.config.local_region_id
    }

    /// Return the configured `(udp_recv_buf_bytes, udp_send_buf_bytes)` for [`EdgeUdpNode`] sockets.
    pub fn udp_socket_buffer_sizes(&self) -> (usize, usize) {
        (
            self.config.udp_recv_buf_bytes,
            self.config.udp_send_buf_bytes,
        )
    }

    /// Return the configured [`EdgeRouterConfig::tunnel_rx_batch`], at least `1`.
    pub fn tunnel_rx_batch(&self) -> usize {
        self.config.tunnel_rx_batch.max(1)
    }

    /// Return the configured intra-region RVTN v2 HMAC key, if any.
    pub(crate) fn intra_region_key(&self) -> Option<[u8; 32]> {
        self.config.intra_region_key
    }

    pub(crate) fn validate_config(&self) -> Result<(), &'static str> {
        self.config.validate()
    }

    /// Return the number of currently held packets waiting for cold lookups.
    pub fn held_packet_count(&self) -> usize {
        self.total_held
    }

    /// Look up the currently cached location for `job_id` (if valid and unexpired).
    pub fn cached_location(&self, job_id: JobId, now: Instant) -> Option<&SandboxLocation> {
        self.location_cache
            .get(&job_id)
            .filter(|e| e.expires_at > now)
            .map(|e| &e.location)
    }

    /// Apply a `SandboxLocation` update respecting monotonic `PlacementEpoch` fencing
    /// and active region blackout fencing.
    ///
    /// Returns `true` if applied or refreshed, `false` if rejected as stale or blacked out.
    pub fn update_location_cache(&mut self, loc: SandboxLocation, now: Instant) -> bool {
        if self.region_health.is_blacked_out(loc.region_id) {
            self.metrics.stale_epochs_rejected += 1;
            return false;
        }
        if let Some(&highest) = self.highest_seen_epoch.get(&loc.job_id) {
            if loc.epoch < highest {
                self.metrics.stale_epochs_rejected += 1;
                return false;
            }
            if loc.epoch == highest
                && let Some(existing) = self.location_cache.get(&loc.job_id)
                && existing.location.worker_id != loc.worker_id
            {
                self.metrics.stale_epochs_rejected += 1;
                return false;
            }
        }

        if let Some(old) = self.location_cache.remove(&loc.job_id)
            && let Some(set) = self.worker_index.get_mut(&old.location.worker_id)
        {
            set.remove(&loc.job_id);
            if set.is_empty() {
                self.worker_index.remove(&old.location.worker_id);
            }
        }

        self.highest_seen_epoch.insert(loc.job_id, loc.epoch);
        self.worker_index
            .entry(loc.worker_id)
            .or_default()
            .insert(loc.job_id);
        self.location_cache.insert(
            loc.job_id,
            CachedLocation {
                location: loc,
                expires_at: now + self.config.cache_ttl,
            },
        );
        true
    }

    /// Immediately evict every cached sandbox entry pointing to a departed worker.
    ///
    /// Highest seen placement epochs are preserved so stale lookup replicas can never
    /// repopulate the departed worker's old epoch.
    pub fn on_worker_departed(&mut self, worker_id: WorkerId) -> usize {
        let Some(sandboxes) = self.worker_index.remove(&worker_id) else {
            return 0;
        };
        let count = sandboxes.len();
        for sid in sandboxes {
            self.location_cache.remove(&sid);
        }
        self.metrics.worker_departure_evictions += count as u64;
        count
    }

    /// Evict a cached egress port block binding (e.g., on release notification).
    pub fn evict_port_block_cache(&mut self, ip: Ipv4Addr, port: u16) {
        if let Some(block_idx) = self.port_to_block_index(port) {
            self.port_block_cache.remove(&(ip, block_idx));
        }
    }

    /// Route an inbound raw IPv4/IPv6 packet from the internet.
    pub fn route_internet_packet(&mut self, raw_packet: &[u8], now: Instant) -> RouteAction {
        let mut frame = Vec::new();
        match self.route_internet_packet_fast(raw_packet, now, &mut frame) {
            FastRouteOutcome::ForwardToWorker {
                worker_id,
                worker_addr,
                job_id,
                epoch,
            } => RouteAction::ForwardToWorker {
                worker_id,
                worker_addr,
                job_id,
                epoch,
                frame,
            },
            FastRouteOutcome::HairpinToRegion {
                target_region_id,
                peer_edge_addr,
                job_id,
                epoch,
            } => RouteAction::HairpinToRegion {
                target_region_id,
                peer_edge_addr,
                job_id,
                epoch,
                frame,
            },
            FastRouteOutcome::Held(key) => RouteAction::Held { key },
            FastRouteOutcome::Dropped(reason) => RouteAction::Dropped(reason),
        }
    }

    /// Route an authenticated edge control-endpoint IPv6 packet destined to a sandbox's
    /// dedicated `/48` control prefix (`fd00:7276:0001::/48`) into a canonical
    /// `CONTROL_ENDPOINT` UDP tunnel datagram.
    pub fn route_control_packet(
        &mut self,
        job_id: JobId,
        raw_control_packet: &[u8],
        now: Instant,
    ) -> RouteAction {
        let Ok(ParsedPacket::Ipv6 { dst_ip, .. }) = parse_ip_packet(raw_control_packet) else {
            return RouteAction::Dropped(DropReason::InvalidControlAddress);
        };
        if extract_sandbox_from_control_ipv6(self.config.control_prefix_48, dst_ip) != Some(job_id)
        {
            return RouteAction::Dropped(DropReason::InvalidControlAddress);
        }
        let mut frame = Vec::new();
        match self.forward_to_sandbox_fast(
            job_id,
            raw_control_packet,
            TunnelFlags::CONTROL_ENDPOINT,
            now,
            &mut frame,
        ) {
            FastRouteOutcome::ForwardToWorker {
                worker_id,
                worker_addr,
                job_id,
                epoch,
            } => RouteAction::ForwardToWorker {
                worker_id,
                worker_addr,
                job_id,
                epoch,
                frame,
            },
            FastRouteOutcome::HairpinToRegion {
                target_region_id,
                peer_edge_addr,
                job_id,
                epoch,
            } => RouteAction::HairpinToRegion {
                target_region_id,
                peer_edge_addr,
                job_id,
                epoch,
                frame,
            },
            FastRouteOutcome::Held(key) => RouteAction::Held { key },
            FastRouteOutcome::Dropped(reason) => RouteAction::Dropped(reason),
        }
    }

    /// Zero-allocation TUN-side routing for edge-initiated connections to sandboxes.
    ///
    /// Returns `Some(outcome)` when `config.edge_ingress_addr` is configured and `raw_packet`
    /// is an IPv6 packet destined to `config.data_prefix_48`: forwards with
    /// [`TunnelFlags::EDGE_INGRESS`] if `src_ip == edge_ingress_addr`, or drops with
    /// [`DropReason::InvalidEdgeIngressSource`] otherwise. Returns `None` for all other packets
    /// (or when `edge_ingress_addr` is `None`) so the caller falls through to
    /// [`Self::route_internet_packet_fast`] unchanged.
    pub fn route_edge_ingress_packet_fast(
        &mut self,
        raw_packet: &[u8],
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> Option<FastRouteOutcome> {
        let ingress_addr = self.config.edge_ingress_addr?;
        if ingress_addr.octets()[..6] != self.config.edge_ingress_prefix_48 {
            return None;
        }
        if raw_packet.len() < 40
            || (raw_packet[0] >> 4) != 6
            || raw_packet[24..30] != self.config.data_prefix_48
        {
            return None;
        }
        let Ok(ParsedPacket::Ipv6 { src_ip, dst_ip, .. }) = parse_ip_packet(raw_packet) else {
            return None;
        };
        let job_id = extract_job_id_from_ipv6(self.config.data_prefix_48, dst_ip)?;
        if src_ip != ingress_addr {
            self.metrics.edge_ingress_source_drops += 1;
            return Some(FastRouteOutcome::Dropped(
                DropReason::InvalidEdgeIngressSource,
            ));
        }
        let outcome = self.forward_to_sandbox_fast(
            job_id,
            raw_packet,
            TunnelFlags::EDGE_INGRESS,
            now,
            out_frame,
        );
        if matches!(outcome, FastRouteOutcome::ForwardToWorker { .. }) {
            self.metrics.edge_ingress_routed += 1;
        }
        Some(outcome)
    }

    /// Zero-allocation hot path for routing an inbound internet packet into a reusable `out_frame` buffer.
    pub fn route_internet_packet_fast(
        &mut self,
        raw_packet: &[u8],
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> FastRouteOutcome {
        let parsed = match parse_ip_packet(raw_packet) {
            Ok(p) => p,
            Err(_) => {
                self.metrics.malformed_packets_dropped += 1;
                return FastRouteOutcome::Dropped(DropReason::MalformedPacket);
            }
        };

        match parsed {
            ParsedPacket::Ipv4 {
                dst_ip, transport, ..
            } if self.config.shared_egress_ips.contains(&dst_ip) => {
                self.route_shared_egress_ipv4(raw_packet, dst_ip, transport, now, out_frame)
            }
            ParsedPacket::Ipv4 {
                dst_ip,
                is_fragmented,
                transport,
                ..
            } => {
                let is_icmp_err = matches!(transport, Ipv4TransportInfo::IcmpError { .. });
                self.route_dedicated_ip(
                    raw_packet,
                    IpAddr::V4(dst_ip),
                    is_fragmented,
                    is_icmp_err,
                    now,
                    out_frame,
                )
            }
            ParsedPacket::Ipv6 {
                dst_ip,
                is_fragmented,
                ..
            } => self.route_dedicated_ip(
                raw_packet,
                IpAddr::V6(dst_ip),
                is_fragmented,
                false,
                now,
                out_frame,
            ),
        }
    }

    fn route_shared_egress_ipv4(
        &mut self,
        raw_packet: &[u8],
        dst_ip: Ipv4Addr,
        transport: Ipv4TransportInfo,
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> FastRouteOutcome {
        let (lookup_port, is_icmp_error) = match transport {
            Ipv4TransportInfo::NonFirstFragment { .. } => {
                self.metrics.non_first_fragments_dropped += 1;
                return FastRouteOutcome::Dropped(DropReason::NonFirstFragmentOnSharedEgressIp);
            }
            Ipv4TransportInfo::Ports { dst_port, .. } => (dst_port, false),
            Ipv4TransportInfo::IcmpEcho { id, .. } => (id, false),
            Ipv4TransportInfo::IcmpError {
                inner_src_ip,
                inner_source_port_or_id,
                ..
            } => {
                if inner_src_ip != dst_ip {
                    return FastRouteOutcome::Dropped(DropReason::IcmpQuotedSourceMismatch);
                }
                (inner_source_port_or_id, true)
            }
            Ipv4TransportInfo::Other { .. } => {
                return FastRouteOutcome::Dropped(DropReason::UnsupportedSharedEgressTransport);
            }
        };

        let Some(block_index) = self.port_to_block_index(lookup_port) else {
            return FastRouteOutcome::Dropped(DropReason::PortBlockNotFound);
        };

        let job_id = match self.resolve_port_block_cached(dst_ip, block_index, lookup_port, now) {
            LookupResult::Found(sid) => sid,
            LookupResult::NotFound => {
                return FastRouteOutcome::Dropped(DropReason::PortBlockNotFound);
            }
            LookupResult::Pending => {
                let key = HoldKey::PortBlock {
                    ip: dst_ip,
                    block_index,
                };
                return self.hold_packet(
                    key,
                    HeldPacket {
                        raw_packet: raw_packet.to_vec(),
                        received_at: now,
                        flags: TunnelFlags::EGRESS_RETURN,
                        pre_resolved_sandbox: None,
                    },
                );
            }
        };

        let outcome = self.forward_to_sandbox_fast(
            job_id,
            raw_packet,
            TunnelFlags::EGRESS_RETURN,
            now,
            out_frame,
        );
        if matches!(
            outcome,
            FastRouteOutcome::ForwardToWorker { .. } | FastRouteOutcome::HairpinToRegion { .. }
        ) {
            if is_icmp_error {
                self.metrics.icmp_errors_routed += 1;
            } else {
                self.metrics.egress_returns_routed += 1;
            }
        }
        outcome
    }

    fn route_dedicated_ip(
        &mut self,
        raw_packet: &[u8],
        dst_ip: IpAddr,
        is_fragmented: bool,
        is_icmp_error: bool,
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> FastRouteOutcome {
        let job_id = match self.resolve_dedicated_ip_cached(dst_ip, now) {
            LookupResult::Found(sid) => sid,
            LookupResult::NotFound => {
                return FastRouteOutcome::Dropped(DropReason::DedicatedIpNotFound);
            }
            LookupResult::Pending => {
                let key = HoldKey::DedicatedIp(dst_ip);
                return self.hold_packet(
                    key,
                    HeldPacket {
                        raw_packet: raw_packet.to_vec(),
                        received_at: now,
                        flags: TunnelFlags::DEDICATED_INGRESS,
                        pre_resolved_sandbox: None,
                    },
                );
            }
        };

        let outcome = self.forward_to_sandbox_fast(
            job_id,
            raw_packet,
            TunnelFlags::DEDICATED_INGRESS,
            now,
            out_frame,
        );
        if matches!(
            outcome,
            FastRouteOutcome::ForwardToWorker { .. } | FastRouteOutcome::HairpinToRegion { .. }
        ) {
            self.metrics.dedicated_ingress_routed += 1;
            if is_fragmented {
                self.metrics.dedicated_fragments_forwarded += 1;
            }
            if is_icmp_error {
                self.metrics.icmp_errors_routed += 1;
            }
        }
        outcome
    }

    fn forward_to_sandbox_fast(
        &mut self,
        job_id: JobId,
        raw_packet: &[u8],
        flags: TunnelFlags,
        now: Instant,
        out_frame: &mut Vec<u8>,
    ) -> FastRouteOutcome {
        let loc = match self.resolve_location_cached(job_id, now) {
            LookupResult::Found(l) => l,
            LookupResult::NotFound => {
                return FastRouteOutcome::Dropped(DropReason::LocationNotFound);
            }
            LookupResult::Pending => {
                let key = HoldKey::SandboxLocation(job_id);
                return self.hold_packet(
                    key,
                    HeldPacket {
                        raw_packet: raw_packet.to_vec(),
                        received_at: now,
                        flags,
                        pre_resolved_sandbox: Some(job_id),
                    },
                );
            }
        };

        if loc.region_id == self.config.local_region_id {
            let hdr = TunnelHeader::data(
                loc.job_id,
                loc.network_id,
                loc.epoch,
                self.config.local_region_id,
                loc.region_id,
                flags,
                raw_packet.len() as u32,
            );
            if encode_intra_region_frame_into(
                &hdr,
                raw_packet,
                self.config.intra_region_key.as_ref(),
                out_frame,
            )
            .is_err()
            {
                return FastRouteOutcome::Dropped(DropReason::InvalidTunnelFrame);
            }
            FastRouteOutcome::ForwardToWorker {
                worker_id: loc.worker_id,
                worker_addr: loc.worker_addr,
                job_id: loc.job_id,
                epoch: loc.epoch,
            }
        } else {
            if flags.contains(TunnelFlags::EDGE_INGRESS) {
                self.metrics.edge_ingress_remote_region_drops += 1;
                return FastRouteOutcome::Dropped(DropReason::EdgeIngressRemoteRegion);
            }
            if self.region_health.is_blacked_out(loc.region_id) {
                self.metrics.blackout_relay_drops += 1;
                self.blackout_counters.inc_relay_drops();
                return FastRouteOutcome::Dropped(DropReason::RegionBlackedOut);
            }
            // L10 cross-region hairpin relay: authenticate & encrypt with ChaCha20-Poly1305.
            let Some(peer_state) = self.region_peers.get_mut(&loc.region_id) else {
                return FastRouteOutcome::Dropped(DropReason::UnknownRemoteRegion);
            };
            let prefix = peer_state.next_tx_prefix(self.config.local_region_id);
            let hdr = TunnelHeader::data(
                loc.job_id,
                loc.network_id,
                loc.epoch,
                self.config.local_region_id,
                loc.region_id,
                flags.union(TunnelFlags::HAIRPIN_RETURN),
                0,
            );
            match seal_hairpin_frame(&hdr, &peer_state.tx.subkey, prefix, raw_packet) {
                Ok(sealed) => {
                    *out_frame = sealed;
                    self.metrics.hairpin_return_sent += 1;
                    FastRouteOutcome::HairpinToRegion {
                        target_region_id: loc.region_id,
                        peer_edge_addr: peer_state.peer.peer_edge_addr,
                        job_id: loc.job_id,
                        epoch: loc.epoch,
                    }
                }
                Err(_) => FastRouteOutcome::Dropped(DropReason::InvalidTunnelFrame),
            }
        }
    }

    fn port_to_block_index(&self, port: u16) -> Option<u16> {
        if self.config.port_block_size == 0 || port < self.config.port_block_start {
            return None;
        }
        Some((port - self.config.port_block_start) / self.config.port_block_size)
    }

    fn resolve_dedicated_ip_cached(&mut self, ip: IpAddr, now: Instant) -> LookupResult<JobId> {
        if let Some(entry) = self.dedicated_cache.get(&ip)
            && entry.expires_at > now
        {
            self.metrics.cache_hits += 1;
            return LookupResult::Found(entry.value);
        }
        self.metrics.cache_misses += 1;
        match self.dedicated_lookup.lookup_dedicated_ip(ip) {
            LookupResult::Found(sid) => {
                self.dedicated_cache.insert(
                    ip,
                    CachedBinding {
                        value: sid,
                        expires_at: now + self.config.cache_ttl,
                    },
                );
                LookupResult::Found(sid)
            }
            other => other,
        }
    }

    fn resolve_port_block_cached(
        &mut self,
        ip: Ipv4Addr,
        block_index: u16,
        port: u16,
        now: Instant,
    ) -> LookupResult<JobId> {
        if let Some(entry) = self.port_block_cache.get(&(ip, block_index))
            && entry.expires_at > now
        {
            self.metrics.cache_hits += 1;
            return LookupResult::Found(entry.value);
        }
        self.metrics.cache_misses += 1;
        match self.port_block_lookup.lookup_port_block(ip, port) {
            LookupResult::Found(sid) => {
                self.port_block_cache.insert(
                    (ip, block_index),
                    CachedBinding {
                        value: sid,
                        expires_at: now + self.config.cache_ttl,
                    },
                );
                LookupResult::Found(sid)
            }
            other => other,
        }
    }

    fn resolve_location_cached(
        &mut self,
        job_id: JobId,
        now: Instant,
    ) -> LookupResult<SandboxLocation> {
        if let Some(entry) = self.location_cache.get(&job_id)
            && entry.expires_at > now
        {
            self.metrics.cache_hits += 1;
            return LookupResult::Found(entry.location.clone());
        }
        self.metrics.cache_misses += 1;
        match self.location_lookup.lookup_location(job_id) {
            LookupResult::Found(loc) => {
                if self.update_location_cache(loc.clone(), now) {
                    LookupResult::Found(loc)
                } else if let Some(cached) = self.location_cache.get(&job_id) {
                    LookupResult::Found(cached.location.clone())
                } else {
                    LookupResult::NotFound
                }
            }
            other => other,
        }
    }

    fn hold_packet(&mut self, key: HoldKey, pkt: HeldPacket) -> FastRouteOutcome {
        if self.total_held >= self.config.max_total_held {
            self.metrics.hold_overflow_drops += 1;
            return FastRouteOutcome::Dropped(DropReason::HoldQueueFull);
        }
        let queue = self.pending_holds.entry(key).or_default();
        if queue.len() >= self.config.max_held_per_key {
            self.metrics.hold_overflow_drops += 1;
            return FastRouteOutcome::Dropped(DropReason::HoldQueueFull);
        }
        queue.push_back(pkt);
        self.total_held += 1;
        self.metrics.packets_held += 1;
        FastRouteOutcome::Held(key)
    }

    /// Re-query pending cold-lookup keys, expire timed-out packets, and emit newly routable packets.
    pub fn poll_pending_holds(&mut self, now: Instant) -> Vec<RouteAction> {
        if self.pending_holds.is_empty() {
            return Vec::new();
        }
        let keys: Vec<HoldKey> = self.pending_holds.keys().copied().collect();
        let mut actions = Vec::new();

        for key in keys {
            // First expire any packets that exceeded hold_ttl.
            let mut should_remove = false;
            if let Some(q) = self.pending_holds.get_mut(&key) {
                while let Some(front) = q.front() {
                    if now.saturating_duration_since(front.received_at) >= self.config.hold_ttl {
                        q.pop_front();
                        self.total_held = self.total_held.saturating_sub(1);
                        self.metrics.hold_timeout_drops += 1;
                    } else {
                        break;
                    }
                }
                if q.is_empty() {
                    should_remove = true;
                }
            }
            if should_remove {
                self.pending_holds.remove(&key);
                continue;
            }

            // Re-check lookup readiness for this key.
            let resolved = match key {
                HoldKey::DedicatedIp(ip) => match self.dedicated_lookup.lookup_dedicated_ip(ip) {
                    LookupResult::Found(sid) => {
                        self.dedicated_cache.insert(
                            ip,
                            CachedBinding {
                                value: sid,
                                expires_at: now + self.config.cache_ttl,
                            },
                        );
                        Some(true)
                    }
                    LookupResult::NotFound => Some(false),
                    LookupResult::Pending => None,
                },
                HoldKey::PortBlock { ip, block_index } => {
                    let probe_port = self
                        .config
                        .port_block_start
                        .saturating_add(block_index.saturating_mul(self.config.port_block_size));
                    match self.port_block_lookup.lookup_port_block(ip, probe_port) {
                        LookupResult::Found(sid) => {
                            self.port_block_cache.insert(
                                (ip, block_index),
                                CachedBinding {
                                    value: sid,
                                    expires_at: now + self.config.cache_ttl,
                                },
                            );
                            Some(true)
                        }
                        LookupResult::NotFound => Some(false),
                        LookupResult::Pending => None,
                    }
                }
                HoldKey::SandboxLocation(sid) => match self.location_lookup.lookup_location(sid) {
                    LookupResult::Found(loc) => {
                        self.update_location_cache(loc, now);
                        Some(true)
                    }
                    LookupResult::NotFound => Some(false),
                    LookupResult::Pending => None,
                },
            };

            let Some(found) = resolved else {
                continue;
            };

            let Some(mut queue) = self.pending_holds.remove(&key) else {
                continue;
            };
            self.total_held = self.total_held.saturating_sub(queue.len());

            if !found {
                continue;
            }

            while let Some(held) = queue.pop_front() {
                if let Some(sid) = held.pre_resolved_sandbox {
                    let mut frame = Vec::new();
                    let outcome = self.forward_to_sandbox_fast(
                        sid,
                        &held.raw_packet,
                        held.flags,
                        now,
                        &mut frame,
                    );
                    match outcome {
                        FastRouteOutcome::ForwardToWorker {
                            worker_id,
                            worker_addr,
                            job_id,
                            epoch,
                        } => {
                            self.metrics.held_packets_delivered += 1;
                            actions.push(RouteAction::ForwardToWorker {
                                worker_id,
                                worker_addr,
                                job_id,
                                epoch,
                                frame,
                            });
                        }
                        FastRouteOutcome::HairpinToRegion {
                            target_region_id,
                            peer_edge_addr,
                            job_id,
                            epoch,
                        } => {
                            self.metrics.held_packets_delivered += 1;
                            actions.push(RouteAction::HairpinToRegion {
                                target_region_id,
                                peer_edge_addr,
                                job_id,
                                epoch,
                                frame,
                            });
                        }
                        FastRouteOutcome::Held(_) | FastRouteOutcome::Dropped(_) => {}
                    }
                } else {
                    let action = self.route_internet_packet(&held.raw_packet, now);
                    if matches!(
                        action,
                        RouteAction::ForwardToWorker { .. } | RouteAction::HairpinToRegion { .. }
                    ) {
                        self.metrics.held_packets_delivered += 1;
                        actions.push(action);
                    }
                }
            }
        }

        actions
    }

    /// Handle a UDP frame received from a local worker switch (`Moved`, `UnknownSandbox`, or outbound `Data`).
    pub fn handle_worker_frame(&mut self, frame: &[u8], now: Instant) -> WorkerControlAction {
        match verify_worker_frame(frame, self.config.intra_region_key.as_ref()) {
            Ok((hdr, payload)) => self.handle_verified_worker_frame(hdr, payload, now),
            Err(reason) => WorkerControlAction::Dropped(reason),
        }
    }

    /// [`Self::handle_worker_frame`] after [`verify_worker_frame`] has accepted the frame.
    pub(crate) fn handle_verified_worker_frame(
        &mut self,
        hdr: TunnelHeader,
        payload: &[u8],
        now: Instant,
    ) -> WorkerControlAction {
        match hdr.msg_type {
            TunnelMessageType::Moved => {
                let Ok(moved) = MovedPayload::decode(payload) else {
                    return WorkerControlAction::Dropped(DropReason::InvalidTunnelFrame);
                };
                // Moved must strictly advance epoch and never point to a blacked-out region.
                if self.region_health.is_blacked_out(moved.new_region_id) {
                    self.metrics.stale_epochs_rejected += 1;
                    return WorkerControlAction::IgnoredStaleEpoch;
                }
                if let Some(&highest) = self.highest_seen_epoch.get(&hdr.job_id)
                    && moved.new_epoch <= highest
                {
                    self.metrics.stale_epochs_rejected += 1;
                    return WorkerControlAction::IgnoredStaleEpoch;
                }
                let loc = SandboxLocation {
                    job_id: hdr.job_id,
                    worker_id: moved.new_worker_id,
                    worker_addr: moved.new_worker_addr,
                    epoch: moved.new_epoch,
                    network_id: hdr.network_id,
                    region_id: moved.new_region_id,
                };
                self.update_location_cache(loc, now);
                self.metrics.moved_updates_applied += 1;

                // Release any packets held for this sandbox now that we know its new worker.
                let released = self.release_held_for_sandbox(hdr.job_id, now);
                WorkerControlAction::MovedApplied {
                    job_id: hdr.job_id,
                    new_worker_id: moved.new_worker_id,
                    new_epoch: moved.new_epoch,
                    released_actions: released,
                }
            }
            TunnelMessageType::UnknownSandbox => {
                if let Some(&highest) = self.highest_seen_epoch.get(&hdr.job_id)
                    && hdr.epoch < highest
                {
                    self.metrics.stale_epochs_rejected += 1;
                    return WorkerControlAction::IgnoredStaleEpoch;
                }
                if let Some(old) = self.location_cache.remove(&hdr.job_id)
                    && let Some(set) = self.worker_index.get_mut(&old.location.worker_id)
                {
                    set.remove(&hdr.job_id);
                    if set.is_empty() {
                        self.worker_index.remove(&old.location.worker_id);
                    }
                }
                self.metrics.unknown_sandbox_evictions += 1;
                WorkerControlAction::UnknownSandboxEvicted { job_id: hdr.job_id }
            }
            TunnelMessageType::Data => {
                let Ok(parsed) = parse_ip_packet(payload) else {
                    self.metrics.malformed_packets_dropped += 1;
                    if hdr.flags.contains(TunnelFlags::EDGE_INGRESS) {
                        self.metrics.edge_ingress_reply_drops += 1;
                    }
                    return WorkerControlAction::Dropped(DropReason::MalformedPacket);
                };
                if hdr.flags.contains(TunnelFlags::EDGE_INGRESS) {
                    let Some(ingress_addr) = self.config.edge_ingress_addr else {
                        self.metrics.edge_ingress_reply_drops += 1;
                        return WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply);
                    };
                    if ingress_addr.octets()[..6] != self.config.edge_ingress_prefix_48 {
                        self.metrics.edge_ingress_reply_drops += 1;
                        return WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply);
                    }
                    let expected_src = derive_sandbox_ipv6(self.config.data_prefix_48, hdr.job_id);
                    return match parsed {
                        ParsedPacket::Ipv6 {
                            src_ip,
                            dst_ip,
                            transport,
                            ..
                        } if src_ip == expected_src
                            && dst_ip == ingress_addr
                            && transport.is_edge_ingress_reply() =>
                        {
                            self.metrics.edge_ingress_replies_accepted += 1;
                            WorkerControlAction::EmitEdgeIngressReply {
                                payload: payload.to_vec(),
                            }
                        }
                        _ => {
                            self.metrics.edge_ingress_reply_drops += 1;
                            WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
                        }
                    };
                }
                let src_ip = parsed.src_ip();
                let explicit_remote =
                    hdr.dst_region_id != 0 && hdr.dst_region_id != self.config.local_region_id;
                let origin_region = if explicit_remote {
                    Some(hdr.dst_region_id)
                } else {
                    self.config.remote_public_ip_regions.get(&src_ip).copied()
                };

                if let Some(origin_region_id) = origin_region
                    && origin_region_id != self.config.local_region_id
                {
                    if self.region_health.is_blacked_out(origin_region_id) {
                        self.metrics.blackout_relay_drops += 1;
                        self.blackout_counters.inc_relay_drops();
                        return WorkerControlAction::Dropped(DropReason::RegionBlackedOut);
                    }
                    let Some(peer_state) = self.region_peers.get_mut(&origin_region_id) else {
                        return WorkerControlAction::Dropped(DropReason::UnknownRemoteRegion);
                    };
                    let prefix = peer_state.next_tx_prefix(self.config.local_region_id);
                    let hairpin_hdr = TunnelHeader::data(
                        hdr.job_id,
                        hdr.network_id,
                        hdr.epoch,
                        self.config.local_region_id,
                        origin_region_id,
                        hdr.flags
                            .without(TunnelFlags::AUTHENTICATED)
                            .union(TunnelFlags::HAIRPIN_OUTBOUND),
                        0,
                    );
                    match seal_hairpin_frame(&hairpin_hdr, &peer_state.tx.subkey, prefix, payload) {
                        Ok(sealed) => {
                            self.metrics.hairpin_outbound_sent += 1;
                            WorkerControlAction::HairpinToOriginRegion {
                                origin_region_id,
                                peer_edge_addr: peer_state.peer.peer_edge_addr,
                                job_id: hdr.job_id,
                                frame: sealed,
                            }
                        }
                        Err(_) => WorkerControlAction::Dropped(DropReason::InvalidTunnelFrame),
                    }
                } else {
                    WorkerControlAction::EmitToInternet {
                        payload: payload.to_vec(),
                    }
                }
            }
            TunnelMessageType::HairpinEncap => {
                WorkerControlAction::Dropped(DropReason::InvalidTunnelFrame)
            }
        }
    }

    /// Handle an L10 authenticated & encrypted UDP frame received from another region's edge.
    pub fn handle_inter_region_frame(&mut self, frame: &[u8], now: Instant) -> InterRegionAction {
        let Ok(meta) = peek_hairpin_meta(frame) else {
            self.metrics.hairpin_auth_failures += 1;
            return InterRegionAction::Dropped(DropReason::HairpinAuthFailed);
        };
        if meta.header.dst_region_id != self.config.local_region_id {
            self.metrics.hairpin_auth_failures += 1;
            return InterRegionAction::Dropped(DropReason::HairpinAuthFailed);
        }

        let src_region_id = meta.header.src_region_id;
        if self.region_health.is_blacked_out(src_region_id) {
            self.metrics.blackout_fenced_packets += 1;
            self.blackout_counters.inc_fenced_packets();
            return InterRegionAction::Dropped(DropReason::RegionBlackedOut);
        }

        let is_retired_key_id = self
            .retired_region_key_ids
            .get(&src_region_id)
            .is_some_and(|retired| retired.contains(&meta.key_id));

        let Some(peer_state) = self.region_peers.get_mut(&src_region_id) else {
            if is_retired_key_id {
                self.metrics.blackout_fenced_packets += 1;
                self.blackout_counters.inc_fenced_packets();
                return InterRegionAction::Dropped(DropReason::RegionBlackedOut);
            }
            self.metrics.hairpin_auth_failures += 1;
            return InterRegionAction::Dropped(DropReason::UnknownRemoteRegion);
        };
        if peer_state.peer.key_id != meta.key_id {
            if is_retired_key_id {
                self.metrics.blackout_fenced_packets += 1;
                self.blackout_counters.inc_fenced_packets();
                return InterRegionAction::Dropped(DropReason::RegionBlackedOut);
            }
            self.metrics.hairpin_auth_failures += 1;
            return InterRegionAction::Dropped(DropReason::HairpinAuthFailed);
        }
        let plaintext = match peer_state.rx.open(frame, &meta, &peer_state.peer.rx_key) {
            Ok(plaintext) => plaintext,
            Err(reason) => {
                if reason == DropReason::HairpinReplayRejected {
                    self.metrics.hairpin_replay_rejects += 1;
                } else {
                    self.metrics.hairpin_auth_failures += 1;
                }
                return InterRegionAction::Dropped(reason);
            }
        };
        let flags = meta.header.flags;
        if flags.contains(TunnelFlags::HAIRPIN_RETURN) {
            // Return traffic arriving from origin region -> forward to local worker hosting sandbox.
            let sid = meta.header.job_id;
            if let Some(&highest) = self.highest_seen_epoch.get(&sid)
                && meta.header.epoch < highest
            {
                self.metrics.stale_epochs_rejected += 1;
                return InterRegionAction::Dropped(DropReason::StaleEpoch);
            }
            let loc = match self.resolve_location_cached(sid, now) {
                LookupResult::Found(l) => l,
                LookupResult::NotFound => {
                    return InterRegionAction::Dropped(DropReason::LocationNotFound);
                }
                LookupResult::Pending => {
                    let key = HoldKey::SandboxLocation(sid);
                    match self.hold_packet(
                        key,
                        HeldPacket {
                            raw_packet: plaintext,
                            received_at: now,
                            flags: flags
                                .without(TunnelFlags::HAIRPIN_RETURN)
                                .without(TunnelFlags::ENCRYPTED),
                            pre_resolved_sandbox: Some(sid),
                        },
                    ) {
                        FastRouteOutcome::Held(k) => return InterRegionAction::Held { key: k },
                        FastRouteOutcome::Dropped(r) => return InterRegionAction::Dropped(r),
                        _ => return InterRegionAction::Dropped(DropReason::LocationNotFound),
                    }
                }
            };
            if loc.region_id != self.config.local_region_id {
                return InterRegionAction::Dropped(DropReason::LocationNotFound);
            }
            // Local hop (Edge -> local Worker Switch) is intra-region within `local_region_id`
            // (retaining `HAIRPIN_RETURN` while stripping the inter-region `ENCRYPTED` flag).
            let data_hdr = TunnelHeader::data(
                loc.job_id,
                loc.network_id,
                loc.epoch,
                self.config.local_region_id,
                self.config.local_region_id,
                flags.without(TunnelFlags::ENCRYPTED),
                plaintext.len() as u32,
            );
            let mut out = Vec::new();
            if encode_intra_region_frame_into(
                &data_hdr,
                &plaintext,
                self.config.intra_region_key.as_ref(),
                &mut out,
            )
            .is_err()
            {
                return InterRegionAction::Dropped(DropReason::InvalidTunnelFrame);
            }
            self.metrics.hairpin_return_received += 1;
            InterRegionAction::ForwardToWorker {
                worker_id: loc.worker_id,
                worker_addr: loc.worker_addr,
                job_id: loc.job_id,
                epoch: loc.epoch,
                frame: out,
            }
        } else if flags.contains(TunnelFlags::HAIRPIN_OUTBOUND) {
            // Outbound reply arriving from remote worker region stamped with THIS region's public IP.
            let Ok(parsed) = parse_ip_packet(&plaintext) else {
                self.metrics.malformed_packets_dropped += 1;
                return InterRegionAction::Dropped(DropReason::MalformedPacket);
            };
            let src_ip = parsed.src_ip();
            let owned_locally = match src_ip {
                IpAddr::V4(v4) => {
                    self.config.shared_egress_ips.contains(&v4)
                        || self.config.local_dedicated_ips.contains(&src_ip)
                }
                IpAddr::V6(_) => self.config.local_dedicated_ips.contains(&src_ip),
            };
            if !owned_locally {
                return InterRegionAction::Dropped(DropReason::HairpinSourceNotOwned);
            }
            self.metrics.hairpin_outbound_emitted += 1;
            InterRegionAction::EmitToInternet { payload: plaintext }
        } else {
            InterRegionAction::Dropped(DropReason::InvalidTunnelFrame)
        }
    }

    fn release_held_for_sandbox(&mut self, job_id: JobId, now: Instant) -> Vec<RouteAction> {
        let Some(mut queue) = self.pending_holds.remove(&HoldKey::SandboxLocation(job_id)) else {
            return Vec::new();
        };
        self.total_held = self.total_held.saturating_sub(queue.len());
        let mut out = Vec::new();
        while let Some(held) = queue.pop_front() {
            let mut frame = Vec::new();
            match self.forward_to_sandbox_fast(
                job_id,
                &held.raw_packet,
                held.flags,
                now,
                &mut frame,
            ) {
                FastRouteOutcome::ForwardToWorker {
                    worker_id,
                    worker_addr,
                    job_id,
                    epoch,
                } => {
                    self.metrics.held_packets_delivered += 1;
                    out.push(RouteAction::ForwardToWorker {
                        worker_id,
                        worker_addr,
                        job_id,
                        epoch,
                        frame,
                    });
                }
                FastRouteOutcome::HairpinToRegion {
                    target_region_id,
                    peer_edge_addr,
                    job_id,
                    epoch,
                } => {
                    self.metrics.held_packets_delivered += 1;
                    out.push(RouteAction::HairpinToRegion {
                        target_region_id,
                        peer_edge_addr,
                        job_id,
                        epoch,
                        frame,
                    });
                }
                _ => {}
            }
        }
        out
    }
}

/// Real UDP socket runtime driving an [`EdgeRouter`] on loopback or production sockets.
///
/// Uses one dedicated blocking `recv_from` thread per UDP socket (`internet`, `tunnel`,
/// `inter_region`) so inbound and outbound packets wake immediately on kernel delivery with
/// zero idle polling sleep, plus a condvar-parked timer thread for cold-lookup packet holds.
/// Shuts down and joins all reactor threads cleanly on drop.
pub struct EdgeUdpNode {
    router: Arc<Mutex<EdgeRouter>>,
    internet_addr: SocketAddr,
    tunnel_addr: SocketAddr,
    inter_region_addr: SocketAddr,
    internet_sock: Arc<UdpSocket>,
    tunnel_sock: Arc<UdpSocket>,
    inter_region_sock: Arc<UdpSocket>,
    effective_socket_bufs: [(usize, usize); 3],
    tunnel_rx_gro: bool,
    stop: Arc<AtomicBool>,
    hold_signal: Arc<(Mutex<bool>, Condvar)>,
    handles: Vec<JoinHandle<()>>,
}

impl EdgeUdpNode {
    /// Bind UDP sockets (pass `127.0.0.1:0` in tests), configure `SO_RCVBUF`/`SO_SNDBUF`
    /// on all three sockets (`internet`, `tunnel`, `inter_region`) from `router`'s
    /// [`EdgeRouterConfig`], and spawn the blocking edge reactor threads.
    pub fn spawn(
        router: EdgeRouter,
        internet_bind: SocketAddr,
        tunnel_bind: SocketAddr,
        inter_region_bind: SocketAddr,
        internet_egress_peer: Option<SocketAddr>,
    ) -> io::Result<Self> {
        let (req_recv_buf, req_send_buf) = router.udp_socket_buffer_sizes();
        let tunnel_batch = router.tunnel_rx_batch();
        let tunnel_threads = router.config.tunnel_rx_threads.max(1);
        let tunnel_gro = router.config.tunnel_rx_gro;
        let internet_gso = router.config.internet_tx_gso;
        let tunnel_key = router.intra_region_key();

        let internet_sock = UdpSocket::bind(internet_bind)?;
        let tunnel_sock = UdpSocket::bind(tunnel_bind)?;
        let inter_region_sock = UdpSocket::bind(inter_region_bind)?;

        let inet_buf = configure_udp_socket_buffers(&internet_sock, req_recv_buf, req_send_buf);
        let tun_buf = configure_udp_socket_buffers(&tunnel_sock, req_recv_buf, req_send_buf);
        let ir_buf = configure_udp_socket_buffers(&inter_region_sock, req_recv_buf, req_send_buf);

        // Blocking receives with a bounded fallback read timeout; shutdown() sends a 0-byte
        // self-wakeup datagram to each bound address. With several tunnel reactors it reaches
        // one of them; the others leave through the timeout.
        let read_timeout = Some(Duration::from_millis(25));
        internet_sock.set_read_timeout(read_timeout)?;
        tunnel_sock.set_read_timeout(read_timeout)?;
        inter_region_sock.set_read_timeout(read_timeout)?;

        let internet_addr = internet_sock.local_addr()?;
        let tunnel_addr = tunnel_sock.local_addr()?;
        let inter_region_addr = inter_region_sock.local_addr()?;

        let internet_sock = Arc::new(internet_sock);
        let tunnel_sock = Arc::new(tunnel_sock);
        let inter_region_sock = Arc::new(inter_region_sock);
        let mut tunnel_rx_socks = vec![(
            Arc::clone(&tunnel_sock),
            tunnel_gro && enable_udp_gro(&tunnel_sock),
        )];
        if tunnel_threads > 1 {
            rustix::net::sockopt::set_socket_reuseport(&*tunnel_sock, true)?;
        }
        for _ in 1..tunnel_threads {
            let s = bind_reuseport_udp(tunnel_addr)?;
            configure_udp_socket_buffers(&s, req_recv_buf, req_send_buf);
            s.set_read_timeout(read_timeout)?;
            let gro = tunnel_gro && enable_udp_gro(&s);
            tunnel_rx_socks.push((Arc::new(s), gro));
        }

        let router = Arc::new(Mutex::new(router));
        let stop = Arc::new(AtomicBool::new(false));
        let hold_signal = Arc::new((Mutex::new(false), Condvar::new()));

        let mut node = Self {
            router,
            internet_addr,
            tunnel_addr,
            inter_region_addr,
            internet_sock,
            tunnel_sock,
            inter_region_sock,
            effective_socket_bufs: [inet_buf, tun_buf, ir_buf],
            tunnel_rx_gro: tunnel_rx_socks.iter().all(|(_, gro)| *gro),
            stop,
            hold_signal,
            handles: Vec::with_capacity(3 + tunnel_threads),
        };

        // 1. Inbound internet socket reactor (blocking recv_from).
        {
            let router_bg = Arc::clone(&node.router);
            let stop_bg = Arc::clone(&node.stop);
            let hold_bg = Arc::clone(&node.hold_signal);
            let inet_rx = Arc::clone(&node.internet_sock);
            let tun_tx = Arc::clone(&node.tunnel_sock);
            let ir_tx = Arc::clone(&node.inter_region_sock);

            let h = thread::Builder::new()
                .name("rvisor-edge-internet".into())
                .spawn(move || {
                    let mut rx_buf = [0u8; 65_536];
                    let mut tx_buf = Vec::with_capacity(2048);
                    while !stop_bg.load(Ordering::Acquire) {
                        let n = match inet_rx.recv_from(&mut rx_buf) {
                            Ok((n, _src)) => n,
                            Err(e) if is_retryable_recv_err(&e) => continue,
                            Err(_) => break,
                        };
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        if n == 0 {
                            continue;
                        }
                        let now = Instant::now();
                        let outcome = {
                            let mut guard = router_bg.lock().unwrap();
                            guard.route_internet_packet_fast(&rx_buf[..n], now, &mut tx_buf)
                        };
                        match outcome {
                            FastRouteOutcome::ForwardToWorker { worker_addr, .. } => {
                                let _ = tun_tx.send_to(&tx_buf, worker_addr);
                            }
                            FastRouteOutcome::HairpinToRegion { peer_edge_addr, .. } => {
                                let _ = ir_tx.send_to(&tx_buf, peer_edge_addr);
                            }
                            FastRouteOutcome::Held(_) => {
                                notify_holds(&hold_bg);
                            }
                            FastRouteOutcome::Dropped(_) => {}
                        }
                    }
                })?;
            node.handles.push(h);
        }

        // 2. Worker switch tunnel socket reactors (Moved, UnknownSandbox, outbound Data).
        for (tun_rx, gro) in tunnel_rx_socks {
            let router_bg = Arc::clone(&node.router);
            let stop_bg = Arc::clone(&node.stop);
            let inet_tx = Arc::clone(&node.internet_sock);
            let ir_tx = Arc::clone(&node.inter_region_sock);

            let h = thread::Builder::new()
                .name("rvisor-edge-tunnel".into())
                .spawn(move || {
                    let mut rx = vec![[0u8; RX_SLOT]; tunnel_batch];
                    let mut lens = Vec::with_capacity(tunnel_batch);
                    let mut emits = Vec::with_capacity(tunnel_batch);
                    let mut cmsg = gro_cmsg_space();
                    let mut gso_buf = Vec::new();
                    let mut gso_ok = true;
                    while !stop_bg.load(Ordering::Acquire) {
                        let got = if gro {
                            recv_batch_gro(&tun_rx, &mut rx, &mut lens, &mut cmsg, tunnel_batch)
                        } else {
                            recv_batch(&tun_rx, &mut rx, &mut lens)
                        };
                        match got {
                            Ok(()) => {}
                            Err(e) if is_retryable_recv_err(&e) => continue,
                            Err(_) => break,
                        }
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let now = Instant::now();
                        let datagrams = rx
                            .iter()
                            .zip(&lens)
                            .flat_map(|(slot, &(n, seg))| slot[..n].chunks(seg.max(1)));
                        for datagram in datagrams {
                            let action = match verify_worker_frame(datagram, tunnel_key.as_ref()) {
                                Ok((hdr, payload)) => router_bg
                                    .lock()
                                    .unwrap()
                                    .handle_verified_worker_frame(hdr, payload, now),
                                Err(reason) => WorkerControlAction::Dropped(reason),
                            };
                            // Frames carrying a hairpin seq go out at once, so a seq never
                            // waits behind the rest of the batch and falls out of the
                            // peer's replay window; only internet-bound packets wait.
                            match action {
                                WorkerControlAction::EmitToInternet { payload } => {
                                    emits.push(payload);
                                }
                                WorkerControlAction::MovedApplied {
                                    released_actions, ..
                                } => {
                                    for act in released_actions {
                                        dispatch_route_action(&act, &tun_rx, &ir_tx);
                                    }
                                }
                                WorkerControlAction::HairpinToOriginRegion {
                                    peer_edge_addr,
                                    frame,
                                    ..
                                } => {
                                    let _ = ir_tx.send_to(&frame, peer_edge_addr);
                                }
                                WorkerControlAction::UnknownSandboxEvicted { .. }
                                | WorkerControlAction::IgnoredStaleEpoch
                                | WorkerControlAction::EmitEdgeIngressReply { .. }
                                | WorkerControlAction::Dropped(_) => {}
                            }
                        }
                        match internet_egress_peer {
                            Some(peer) if internet_gso => {
                                send_coalesced(&inet_tx, peer, &emits, &mut gso_buf, &mut gso_ok);
                            }
                            Some(peer) => {
                                for payload in &emits {
                                    let _ = inet_tx.send_to(payload, peer);
                                }
                            }
                            None => {}
                        }
                        emits.clear();
                    }
                })?;
            node.handles.push(h);
        }

        // 3. L10 inter-region encrypted tunnel reactor.
        {
            let router_bg = Arc::clone(&node.router);
            let stop_bg = Arc::clone(&node.stop);
            let hold_bg = Arc::clone(&node.hold_signal);
            let inet_tx = Arc::clone(&node.internet_sock);
            let tun_tx = Arc::clone(&node.tunnel_sock);
            let ir_rx = Arc::clone(&node.inter_region_sock);

            let h = thread::Builder::new()
                .name("rvisor-edge-inter-region".into())
                .spawn(move || {
                    let mut rx_buf = [0u8; 65_536];
                    while !stop_bg.load(Ordering::Acquire) {
                        let n = match ir_rx.recv_from(&mut rx_buf) {
                            Ok((n, _src)) => n,
                            Err(e) if is_retryable_recv_err(&e) => continue,
                            Err(_) => break,
                        };
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        if n == 0 {
                            continue;
                        }
                        let now = Instant::now();
                        let action = {
                            let mut guard = router_bg.lock().unwrap();
                            guard.handle_inter_region_frame(&rx_buf[..n], now)
                        };
                        match action {
                            InterRegionAction::ForwardToWorker {
                                worker_addr, frame, ..
                            } => {
                                let _ = tun_tx.send_to(&frame, worker_addr);
                            }
                            InterRegionAction::EmitToInternet { payload } => {
                                if let Some(peer) = internet_egress_peer {
                                    let _ = inet_tx.send_to(&payload, peer);
                                }
                            }
                            InterRegionAction::Held { .. } => {
                                notify_holds(&hold_bg);
                            }
                            InterRegionAction::Dropped(_) => {}
                        }
                    }
                })?;
            node.handles.push(h);
        }

        // 4. Cold-lookup pending hold timer thread (parked indefinitely when idle).
        {
            let router_bg = Arc::clone(&node.router);
            let stop_bg = Arc::clone(&node.stop);
            let hold_bg = Arc::clone(&node.hold_signal);
            let tun_tx = Arc::clone(&node.tunnel_sock);
            let ir_tx = Arc::clone(&node.inter_region_sock);

            let h = thread::Builder::new()
                .name("rvisor-edge-holds".into())
                .spawn(move || {
                    while !stop_bg.load(Ordering::Acquire) {
                        let (released, still_held) = {
                            let mut guard = router_bg.lock().unwrap();
                            let released = if guard.held_packet_count() > 0 {
                                guard.poll_pending_holds(Instant::now())
                            } else {
                                Vec::new()
                            };
                            let still_held = guard.held_packet_count() > 0;
                            (released, still_held)
                        };
                        for act in released {
                            dispatch_route_action(&act, &tun_tx, &ir_tx);
                        }
                        let mut active = hold_bg.0.lock().unwrap();
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        if still_held {
                            *active = false;
                            drop(
                                hold_bg
                                    .1
                                    .wait_timeout(active, Duration::from_micros(250))
                                    .unwrap(),
                            );
                        } else if !*active {
                            drop(hold_bg.1.wait(active).unwrap());
                        } else {
                            *active = false;
                        }
                    }
                })?;
            node.handles.push(h);
        }

        Ok(node)
    }

    pub fn internet_addr(&self) -> SocketAddr {
        self.internet_addr
    }

    /// Whether every tunnel reactor receives with `UDP_GRO` ([`EdgeRouterConfig::tunnel_rx_gro`]
    /// requested and the kernel accepted it).
    pub fn tunnel_rx_gro_enabled(&self) -> bool {
        self.tunnel_rx_gro
    }

    pub fn tunnel_addr(&self) -> SocketAddr {
        self.tunnel_addr
    }

    pub fn inter_region_addr(&self) -> SocketAddr {
        self.inter_region_addr
    }

    /// Return the minimum kernel-reported `(effective_recv_bytes, effective_send_bytes)`
    /// across all three bound UDP sockets (`internet`, `tunnel`, `inter_region`).
    #[inline]
    pub fn effective_socket_buffer_sizes(&self) -> (usize, usize) {
        let min_recv = self
            .effective_socket_bufs
            .iter()
            .map(|&(r, _)| r)
            .min()
            .unwrap_or(0);
        let min_send = self
            .effective_socket_bufs
            .iter()
            .map(|&(_, s)| s)
            .min()
            .unwrap_or(0);
        (min_recv, min_send)
    }

    /// Return the kernel-reported `(effective_recv_bytes, effective_send_bytes)` for each
    /// of the three bound UDP sockets in order: `[internet, tunnel, inter_region]`.
    #[inline]
    pub fn effective_socket_buffer_sizes_by_socket(&self) -> [(usize, usize); 3] {
        self.effective_socket_bufs
    }

    /// Return the currently cached [`SandboxLocation`] for `job_id`, if valid and unexpired.
    pub fn cached_location(&self, job_id: JobId) -> Option<SandboxLocation> {
        self.router
            .lock()
            .unwrap()
            .cached_location(job_id, Instant::now())
            .cloned()
    }

    /// Encapsulate and send an authenticated control-endpoint IPv6 packet to `job_id`
    /// from this edge node's bound `tunnel_addr()` (or `inter_region_addr()` if remote).
    pub fn send_control_packet(
        &self,
        job_id: JobId,
        raw_control_packet: &[u8],
    ) -> Result<(), DropReason> {
        let action = self.router.lock().unwrap().route_control_packet(
            job_id,
            raw_control_packet,
            Instant::now(),
        );
        match action {
            RouteAction::ForwardToWorker {
                worker_addr, frame, ..
            } => {
                let _ = self.tunnel_sock.send_to(&frame, worker_addr);
                Ok(())
            }
            RouteAction::HairpinToRegion {
                peer_edge_addr,
                frame,
                ..
            } => {
                let _ = self.inter_region_sock.send_to(&frame, peer_edge_addr);
                Ok(())
            }
            RouteAction::Held { .. } => {
                notify_holds(&self.hold_signal);
                Ok(())
            }
            RouteAction::Dropped(reason) => Err(reason),
        }
    }

    pub fn add_remote_region_peer(&self, peer: RemoteRegionPeer) {
        self.router.lock().unwrap().add_remote_region_peer(peer);
    }

    pub fn try_add_remote_region_peer(
        &self,
        peer: RemoteRegionPeer,
    ) -> Result<(), PeerRegistrationError> {
        self.router.lock().unwrap().try_add_remote_region_peer(peer)
    }

    pub fn apply_region_status(
        &self,
        event: RegionStatusEvent,
    ) -> Result<BlackoutAction, BlackoutError> {
        self.router.lock().unwrap().apply_region_status(event)
    }

    pub fn is_region_blacked_out(&self, region_id: u16) -> bool {
        self.router.lock().unwrap().is_region_blacked_out(region_id)
    }

    pub fn region_health(&self, region_id: u16) -> Option<RegionHealthRecord> {
        self.router.lock().unwrap().region_health(region_id)
    }

    pub fn blackout_counters(&self) -> BlackoutCountersSnapshot {
        self.router.lock().unwrap().blackout_counters().snapshot()
    }

    pub fn update_location_cache(&self, loc: SandboxLocation) -> bool {
        self.router
            .lock()
            .unwrap()
            .update_location_cache(loc, Instant::now())
    }

    pub fn home_region_hint_for_ipv6(&self, addr: Ipv6Addr) -> Option<u16> {
        self.router.lock().unwrap().home_region_hint_for_ipv6(addr)
    }

    pub fn register_remote_public_ip(&self, ip: IpAddr, origin_region_id: u16) {
        self.router
            .lock()
            .unwrap()
            .register_remote_public_ip(ip, origin_region_id);
    }

    pub fn on_worker_departed(&self, worker_id: WorkerId) -> usize {
        self.router.lock().unwrap().on_worker_departed(worker_id)
    }

    pub fn metrics(&self) -> EdgeRouterMetrics {
        self.router.lock().unwrap().metrics()
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let mut active = self.hold_signal.0.lock().unwrap();
            *active = true;
            self.hold_signal.1.notify_all();
        }
        // A 0-byte self-datagram wakes each socket's reactor; of several tunnel reactors it
        // wakes one, and the rest leave within the 25 ms read timeout.
        let _ = self
            .internet_sock
            .send_to(&[], loopback_wakeup_addr(self.internet_addr));
        let _ = self
            .tunnel_sock
            .send_to(&[], loopback_wakeup_addr(self.tunnel_addr));
        let _ = self
            .inter_region_sock
            .send_to(&[], loopback_wakeup_addr(self.inter_region_addr));
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for EdgeUdpNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Decode a frame from a worker switch and check its intra-region MAC (no router state).
pub(crate) fn verify_worker_frame<'a>(
    frame: &'a [u8],
    intra_region_key: Option<&[u8; 32]>,
) -> Result<(TunnelHeader, &'a [u8]), DropReason> {
    decode_intra_region_frame(frame, intra_region_key).map_err(|e| match e {
        IntraRegionFrameError::AuthenticationFailed
        | IntraRegionFrameError::MissingIntraRegionAuth
        | IntraRegionFrameError::ConflictingCryptoFlags => DropReason::IntraRegionAuthFailed,
        _ => DropReason::InvalidTunnelFrame,
    })
}

fn is_retryable_recv_err(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

/// Block for one datagram into `rx[0]`, then take more without blocking, one per slot,
/// until the socket is empty or every slot is used; `lens` gets `(size, size)` for each.
fn recv_batch(
    sock: &UdpSocket,
    rx: &mut [[u8; RX_SLOT]],
    lens: &mut Vec<(usize, usize)>,
) -> io::Result<()> {
    lens.clear();
    let mut slots = rx.iter_mut();
    if let Some(first) = slots.next() {
        let n = sock.recv(first)?;
        lens.push((n, n));
    }
    for slot in slots {
        match rustix::net::recv(sock, slot, RecvFlags::DONTWAIT) {
            Ok((n, _)) => lens.push((n, n)),
            Err(_) => break,
        }
    }
    Ok(())
}

/// [`recv_batch`] on a socket with `UDP_GRO`: a slot may hold several datagrams laid end to
/// end, each `seg` bytes except a shorter last one, and `lens` gets `(bytes, seg)` per slot.
/// Stops once `max` datagrams are in hand.
#[cfg(target_os = "linux")]
fn recv_batch_gro(
    sock: &UdpSocket,
    rx: &mut [[u8; RX_SLOT]],
    lens: &mut Vec<(usize, usize)>,
    cmsg: &mut [u8],
    max: usize,
) -> io::Result<()> {
    use nix::sys::socket::MsgFlags;
    lens.clear();
    let mut held = 0;
    for (i, slot) in rx.iter_mut().enumerate() {
        let flags = if i == 0 {
            MsgFlags::empty()
        } else {
            MsgFlags::MSG_DONTWAIT
        };
        let (n, seg) = match recv_gro(sock, slot, cmsg, flags) {
            Ok(got) => got,
            Err(e) if i == 0 => return Err(e),
            Err(_) => break,
        };
        lens.push((n, seg));
        held += n.div_ceil(seg.max(1)).max(1);
        if held >= max {
            break;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn recv_batch_gro(
    sock: &UdpSocket,
    rx: &mut [[u8; RX_SLOT]],
    lens: &mut Vec<(usize, usize)>,
    _: &mut [u8],
    _: usize,
) -> io::Result<()> {
    recv_batch(sock, rx, lens)
}

/// One receive on a `UDP_GRO` socket: `(bytes, segment size)`, the size being `bytes` when
/// the kernel did not coalesce.
#[cfg(target_os = "linux")]
fn recv_gro(
    sock: &UdpSocket,
    buf: &mut [u8],
    cmsg: &mut [u8],
    flags: nix::sys::socket::MsgFlags,
) -> io::Result<(usize, usize)> {
    use nix::sys::socket::{ControlMessageOwned, recvmsg};
    use std::os::fd::AsRawFd;
    let mut iov = [io::IoSliceMut::new(buf)];
    let msg = recvmsg::<()>(sock.as_raw_fd(), &mut iov, Some(cmsg), flags)?;
    let seg = msg
        .cmsgs()
        .ok()
        .into_iter()
        .flatten()
        .find_map(|c| match c {
            ControlMessageOwned::UdpGroSegments(s) => usize::try_from(s).ok(),
            _ => None,
        })
        .filter(|&s| s > 0)
        .unwrap_or(msg.bytes);
    Ok((msg.bytes, seg))
}

#[cfg(target_os = "linux")]
fn gro_cmsg_space() -> Vec<u8> {
    nix::cmsg_space!(i32)
}

#[cfg(not(target_os = "linux"))]
fn gro_cmsg_space() -> Vec<u8> {
    Vec::new()
}

/// Most datagrams and bytes in one `UDP_SEGMENT` send (Linux's `UDP_MAX_SEGMENTS` before it
/// was raised; the UDP payload limit of one IPv4 datagram).
const GSO_MAX_SEGMENTS: usize = 64;
const GSO_MAX_BYTES: usize = 65_507;

/// Send `packets` to `dst` in order, each run of equal sizes (closed by a shorter packet) in
/// one `UDP_SEGMENT` send. `gso_ok` is cleared, and every packet sent on its own from then on,
/// once the kernel shows it cannot segment.
fn send_coalesced(
    sock: &UdpSocket,
    dst: SocketAddr,
    packets: &[Vec<u8>],
    buf: &mut Vec<u8>,
    gso_ok: &mut bool,
) {
    let mut start = 0;
    while start < packets.len() {
        let seg = packets[start].len();
        let mut end = start + 1;
        let mut bytes = seg;
        while end < packets.len()
            && end - start < GSO_MAX_SEGMENTS
            && packets[end].len() <= seg
            && packets[end - 1].len() == seg
            && bytes + packets[end].len() <= GSO_MAX_BYTES
        {
            bytes += packets[end].len();
            end += 1;
        }
        let run = &packets[start..end];
        if run.len() == 1 || !*gso_ok || !send_gso(sock, dst, run, seg, buf, gso_ok) {
            for p in run {
                let _ = sock.send_to(p, dst);
            }
        }
        start = end;
    }
}

#[cfg(target_os = "linux")]
fn send_gso(
    sock: &UdpSocket,
    dst: SocketAddr,
    run: &[Vec<u8>],
    seg: usize,
    buf: &mut Vec<u8>,
    gso_ok: &mut bool,
) -> bool {
    use nix::errno::Errno;
    use nix::sys::socket::{ControlMessage, MsgFlags, SockaddrStorage, sendmsg};
    use std::os::fd::AsRawFd;
    let Ok(seg) = u16::try_from(seg) else {
        return false;
    };
    buf.clear();
    for p in run {
        buf.extend_from_slice(p);
    }
    match sendmsg(
        sock.as_raw_fd(),
        &[io::IoSlice::new(buf)],
        &[ControlMessage::UdpGsoSegments(&seg)],
        MsgFlags::empty(),
        Some(&SockaddrStorage::from(dst)),
    ) {
        Ok(_) => true,
        Err(Errno::EIO | Errno::ENOPROTOOPT | Errno::EOPNOTSUPP) => {
            *gso_ok = false;
            false
        }
        Err(_) => false,
    }
}

#[cfg(not(target_os = "linux"))]
fn send_gso(
    _: &UdpSocket,
    _: SocketAddr,
    _: &[Vec<u8>],
    _: usize,
    _: &mut Vec<u8>,
    gso_ok: &mut bool,
) -> bool {
    *gso_ok = false;
    false
}

/// Ask the kernel for `UDP_GRO` on `sock`; `false` where it refuses.
#[cfg(target_os = "linux")]
pub fn enable_udp_gro(sock: &UdpSocket) -> bool {
    nix::sys::socket::setsockopt(sock, nix::sys::socket::sockopt::UdpGroSegment, &true).is_ok()
}

/// Ask the kernel for `UDP_GRO` on `sock`; `false` where it refuses.
#[cfg(not(target_os = "linux"))]
pub fn enable_udp_gro(_: &UdpSocket) -> bool {
    false
}

/// Join the `SO_REUSEPORT` group already bound at `addr`. The first socket binds without the
/// option and sets it afterwards, so an ephemeral bind can never land in another group.
fn bind_reuseport_udp(addr: SocketAddr) -> io::Result<UdpSocket> {
    let family = if addr.is_ipv4() {
        AddressFamily::INET
    } else {
        AddressFamily::INET6
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let fd = rustix::net::socket_with(
        family,
        SocketType::DGRAM,
        rustix::net::SocketFlags::CLOEXEC,
        Some(ipproto::UDP),
    )?;
    // No SOCK_CLOEXEC here: set it straight after creation.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let fd = {
        let fd = rustix::net::socket(family, SocketType::DGRAM, Some(ipproto::UDP))?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        fd
    };
    rustix::net::sockopt::set_socket_reuseport(&fd, true)?;
    rustix::net::bind(&fd, &addr)?;
    Ok(UdpSocket::from(fd))
}

fn notify_holds(hold_signal: &(Mutex<bool>, Condvar)) {
    let mut active = hold_signal.0.lock().unwrap();
    *active = true;
    hold_signal.1.notify_one();
}

fn loopback_wakeup_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port())
        }
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), v6.port())
        }
        other => other,
    }
}

fn dispatch_route_action(
    action: &RouteAction,
    tunnel_sock: &UdpSocket,
    inter_region_sock: &UdpSocket,
) {
    match action {
        RouteAction::ForwardToWorker {
            worker_addr, frame, ..
        } => {
            let _ = tunnel_sock.send_to(frame, worker_addr);
        }
        RouteAction::HairpinToRegion {
            peer_edge_addr,
            frame,
            ..
        } => {
            let _ = inter_region_sock.send_to(frame, peer_edge_addr);
        }
        RouteAction::Held { .. } | RouteAction::Dropped(_) => {}
    }
}

/// Simple thread-safe in-memory directory implementing all three lookup traits
/// (useful for tests, local stacks, and benchmarks).
#[derive(Default)]
pub struct InMemoryDirectory {
    dedicated: Mutex<HashMap<IpAddr, LookupResult<JobId>>>,
    port_blocks: Mutex<HashMap<(Ipv4Addr, u16), LookupResult<JobId>>>,
    locations: Mutex<HashMap<JobId, LookupResult<SandboxLocation>>>,
    port_block_start: u16,
    port_block_size: u16,
}

impl InMemoryDirectory {
    pub fn new(port_block_start: u16, port_block_size: u16) -> Self {
        Self {
            dedicated: Mutex::new(HashMap::new()),
            port_blocks: Mutex::new(HashMap::new()),
            locations: Mutex::new(HashMap::new()),
            port_block_start,
            port_block_size,
        }
    }

    pub fn set_dedicated_ip(&self, ip: IpAddr, result: LookupResult<JobId>) {
        self.dedicated.lock().unwrap().insert(ip, result);
    }

    pub fn set_port_block(&self, ip: Ipv4Addr, block_index: u16, result: LookupResult<JobId>) {
        self.port_blocks
            .lock()
            .unwrap()
            .insert((ip, block_index), result);
    }

    pub fn set_location(&self, job_id: JobId, result: LookupResult<SandboxLocation>) {
        self.locations.lock().unwrap().insert(job_id, result);
    }
}

impl DedicatedIpLookup for InMemoryDirectory {
    fn lookup_dedicated_ip(&self, ip: IpAddr) -> LookupResult<JobId> {
        self.dedicated
            .lock()
            .unwrap()
            .get(&ip)
            .cloned()
            .unwrap_or(LookupResult::NotFound)
    }
}

impl PortBlockLookup for InMemoryDirectory {
    fn lookup_port_block(&self, public_ip: Ipv4Addr, port: u16) -> LookupResult<JobId> {
        if self.port_block_size == 0 || port < self.port_block_start {
            return LookupResult::NotFound;
        }
        let block_index = (port - self.port_block_start) / self.port_block_size;
        self.port_blocks
            .lock()
            .unwrap()
            .get(&(public_ip, block_index))
            .cloned()
            .unwrap_or(LookupResult::NotFound)
    }
}

impl LocationLookup for InMemoryDirectory {
    fn lookup_location(&self, job_id: JobId) -> LookupResult<SandboxLocation> {
        self.locations
            .lock()
            .unwrap()
            .get(&job_id)
            .cloned()
            .unwrap_or(LookupResult::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_1_TO_2: [u8; 32] = [0x11; 32];
    const KEY_2_TO_1: [u8; 32] = [0x22; 32];
    const RELAY_DST: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 90);

    fn relay_dir() -> Arc<InMemoryDirectory> {
        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        let job_id = JobId::new(7, 707);
        dir.set_dedicated_ip(IpAddr::V4(RELAY_DST), LookupResult::Found(job_id));
        dir.set_location(
            job_id,
            LookupResult::Found(SandboxLocation {
                job_id,
                worker_id: 200,
                worker_addr: "127.0.0.1:9".parse().unwrap(),
                epoch: PlacementEpoch(11),
                network_id: 555,
                region_id: 2,
            }),
        );
        dir
    }

    fn relay_peer(local: u16) -> RemoteRegionPeer {
        let (region_id, tx_key, rx_key) = if local == 1 {
            (2, KEY_1_TO_2, KEY_2_TO_1)
        } else {
            (1, KEY_2_TO_1, KEY_1_TO_2)
        };
        RemoteRegionPeer {
            region_id,
            peer_edge_addr: "127.0.0.1:9".parse().unwrap(),
            key_id: 1,
            tx_key,
            rx_key,
        }
    }

    fn relay_router(local: u16) -> EdgeRouter {
        let dir = relay_dir();
        let mut router = EdgeRouter::new(
            EdgeRouterConfig {
                local_region_id: local,
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir,
        );
        router.add_remote_region_peer(relay_peer(local));
        router
    }

    fn relay_frame(router: &mut EdgeRouter) -> Vec<u8> {
        let mut pkt = [0u8; 28];
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&28u16.to_be_bytes());
        pkt[9] = 17;
        pkt[12..16].copy_from_slice(&[203, 0, 113, 1]);
        pkt[16..20].copy_from_slice(&RELAY_DST.octets());
        let RouteAction::HairpinToRegion { frame, .. } =
            router.route_internet_packet(&pkt, Instant::now())
        else {
            panic!("expected HairpinToRegion");
        };
        frame
    }

    fn relay_sender(frame: &[u8]) -> [u8; 16] {
        peek_hairpin_meta(frame).unwrap().sender
    }

    fn relay_key_nonce(frame: &[u8]) -> ([u8; 32], [u8; 12]) {
        let prefix = peek_hairpin_meta(frame).unwrap().prefix();
        let key = derive_relay_subkey(&KEY_1_TO_2, 1, 2, prefix.key_id, &prefix.sender);
        (key.0, prefix.nonce())
    }

    fn set_relay_sender(router: &mut EdgeRouter, sender: [u8; 16], seq: u64) {
        let state = router.region_peers.get_mut(&2).unwrap();
        state.tx = RelaySender {
            subkey: derive_relay_subkey(&state.peer.tx_key, 1, 2, state.peer.key_id, &sender),
            sender,
            seq,
        };
    }

    fn relayed(rx: &mut EdgeRouter, frame: &[u8]) -> bool {
        matches!(
            rx.handle_inter_region_frame(frame, Instant::now()),
            InterRegionAction::ForwardToWorker { .. }
        )
    }

    #[test]
    fn relay_restarted_sender_with_equal_low_bits_and_earlier_clock() {
        let mut rx = relay_router(2);
        let mut tx = relay_router(1);
        set_relay_sender(&mut tx, [7; 16], 100);
        let old: Vec<Vec<u8>> = (0..3).map(|_| relay_frame(&mut tx)).collect();
        for f in &old {
            assert!(relayed(&mut rx, f));
        }
        let mut restarted = relay_router(1);
        let mut sender = [7; 16];
        sender[6] ^= 1;
        set_relay_sender(&mut restarted, sender, 100);
        let new = relay_frame(&mut restarted);
        assert!(
            old.iter()
                .all(|f| relay_key_nonce(f) != relay_key_nonce(&new))
        );
        assert!(relayed(&mut rx, &new));
        assert!(relayed(&mut rx, &relay_frame(&mut restarted)));
        for f in &old {
            assert!(!relayed(&mut rx, f));
        }
    }

    #[test]
    fn re_registered_peer_keeps_its_nonce_sequence() {
        let mut tx = relay_router(1);
        let first = relay_frame(&mut tx);
        tx.add_remote_region_peer(relay_peer(1));
        let second = relay_frame(&mut tx);
        let a = peek_hairpin_meta(&first).unwrap();
        let b = peek_hairpin_meta(&second).unwrap();
        assert_eq!(a.sender, b.sender);
        assert_eq!(a.seq + 1, b.seq);
        assert_ne!(a.prefix().nonce(), b.prefix().nonce());
    }

    #[test]
    fn re_registered_peer_keeps_its_replay_window() {
        let mut tx = relay_router(1);
        let mut rx = relay_router(2);
        let first = relay_frame(&mut tx);
        assert!(relayed(&mut rx, &first));
        rx.add_remote_region_peer(relay_peer(2));
        assert!(!relayed(&mut rx, &first));
        assert!(relayed(&mut rx, &relay_frame(&mut tx)));
    }

    #[test]
    fn key_rotation_unwedges_a_window_pushed_ahead_by_a_future_frame() {
        let mut tx = relay_router(1);
        let mut rx = relay_router(2);
        let year_ns = 365 * 24 * 3600 * 1_000_000_000u64;
        let state = tx.region_peers.get_mut(&2).unwrap();
        state.tx.seq += year_ns;
        assert!(relayed(&mut rx, &relay_frame(&mut tx)));
        tx.region_peers.get_mut(&2).unwrap().tx.seq -= year_ns;
        assert!(!relayed(&mut rx, &relay_frame(&mut tx)));

        let rotate = |mut peer: RemoteRegionPeer| {
            peer.key_id = 2;
            peer.tx_key[0] ^= 0xFF;
            peer.rx_key[0] ^= 0xFF;
            peer
        };
        tx.add_remote_region_peer(rotate(relay_peer(1)));
        rx.add_remote_region_peer(rotate(relay_peer(2)));
        assert!(relayed(&mut rx, &relay_frame(&mut tx)));
    }

    #[test]
    fn relay_receive_key_rotation_forgets_the_cached_subkey_and_window() {
        let mut tx = relay_router(1);
        let mut rx = relay_router(2);
        let sender = [7; 16];
        set_relay_sender(&mut tx, sender, 500);
        assert!(relayed(&mut rx, &relay_frame(&mut tx)));
        let held_back = relay_frame(&mut tx);

        let new_key = [0x33; 32];
        rx.try_add_remote_region_peer(RemoteRegionPeer {
            rx_key: new_key,
            ..relay_peer(2)
        })
        .unwrap();
        assert_eq!(
            rx.handle_inter_region_frame(&held_back, Instant::now()),
            InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
        );

        tx.try_add_remote_region_peer(RemoteRegionPeer {
            tx_key: new_key,
            ..relay_peer(1)
        })
        .unwrap();
        set_relay_sender(&mut tx, sender, 1);
        assert!(relayed(&mut rx, &relay_frame(&mut tx)));
    }

    #[test]
    fn relay_receive_key_rotation_clears_retired_senders_and_the_floor() {
        let mut rx = relay_router(2);
        retire_delivered_sender(&mut rx);
        rx.region_peers.get_mut(&1).unwrap().rx.floor = 77;
        let new_key = [0x33; 32];
        rx.try_add_remote_region_peer(RemoteRegionPeer {
            rx_key: new_key,
            ..relay_peer(2)
        })
        .unwrap();
        assert!(rx.region_peers[&1].rx == RxWindows::default());

        let mut tx = relay_router(1);
        tx.try_add_remote_region_peer(RemoteRegionPeer {
            tx_key: new_key,
            ..relay_peer(1)
        })
        .unwrap();
        set_relay_sender(&mut tx, [7; 16], 1);
        assert!(relayed(&mut rx, &relay_frame(&mut tx)));
    }

    #[test]
    fn relay_concurrent_senders_with_matching_outer_bytes() {
        let send = |middle| {
            std::thread::spawn(move || {
                let mut router = relay_router(1);
                let mut sender = [5; 16];
                sender[8] = middle;
                set_relay_sender(&mut router, sender, 100);
                (0..200)
                    .map(|_| relay_frame(&mut router))
                    .collect::<Vec<_>>()
            })
        };
        let first = send(1);
        let second = send(2);
        let first = first.join().unwrap();
        let second = second.join().unwrap();
        let mut rx = relay_router(2);
        for (a, b) in first.iter().zip(&second) {
            let a_meta = peek_hairpin_meta(a).unwrap();
            let b_meta = peek_hairpin_meta(b).unwrap();
            assert_eq!(a_meta.seq, b_meta.seq);
            let start = TunnelHeader::WIRE_LEN + RelayEnvelopePrefix::WIRE_LEN;
            let end = start + a_meta.header.payload_len as usize;
            assert_ne!(a[start..end], b[start..end]);
            for frame in [a, b] {
                assert!(relayed(&mut rx, frame));
                assert!(!relayed(&mut rx, frame));
            }
        }
        for frame in first.iter().chain(&second) {
            assert!(!relayed(&mut rx, frame));
        }
    }

    fn retire_delivered_sender(rx: &mut EdgeRouter) -> (Vec<u8>, Vec<u8>) {
        let mut refreshed = relay_router(1);
        assert!(relayed(rx, &relay_frame(&mut refreshed)));

        let mut tx = relay_router(1);
        set_relay_sender(&mut tx, [7; 16], 100);
        let delivered = relay_frame(&mut tx);
        let held_back = relay_frame(&mut tx);
        assert!(relayed(rx, &delivered));
        for _ in 2..MAX_RX_SENDERS_PER_REGION {
            assert!(relayed(rx, &relay_frame(&mut relay_router(1))));
        }
        assert!(relayed(rx, &relay_frame(&mut refreshed)));
        assert!(rx.region_peers[&1].rx.retired.is_empty());
        assert!(relayed(rx, &relay_frame(&mut relay_router(1))));

        let state = &rx.region_peers[&1].rx;
        let meta = peek_hairpin_meta(&delivered).unwrap();
        assert_eq!(state.live.len(), MAX_RX_SENDERS_PER_REGION);
        assert!(!state.live.contains_key(&meta.sender));
        assert_eq!(state.retired.len(), 1);
        assert_eq!(state.retired.get(&meta.sender), Some(&meta.seq));
        (delivered, held_back)
    }

    #[test]
    fn evicted_senders_cannot_replay_delivered_frames() {
        let mut rx = relay_router(2);
        let (delivered, held_back) = retire_delivered_sender(&mut rx);
        assert!(!relayed(&mut rx, &delivered));
        assert!(relayed(&mut rx, &held_back));
        assert!(!relayed(&mut rx, &held_back));
        assert!(!relayed(&mut rx, &delivered));
    }

    #[test]
    fn relay_bad_tag_from_a_retired_sender_keeps_its_bound() {
        let mut rx = relay_router(2);
        let (delivered, held_back) = retire_delivered_sender(&mut rx);
        let before = rx.region_peers[&1].rx.clone();
        let mut forged = held_back.clone();
        *forged.last_mut().unwrap() ^= 1;
        assert_eq!(
            rx.handle_inter_region_frame(&forged, Instant::now()),
            InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
        );
        assert!(rx.region_peers[&1].rx == before);
        assert!(!relayed(&mut rx, &delivered));
        assert!(relayed(&mut rx, &held_back));
    }

    #[test]
    fn long_lived_edge_keeps_getting_through_after_sender_churn() {
        let mut rx = relay_router(2);
        let mut long_lived = relay_router(1);
        assert!(relayed(&mut rx, &relay_frame(&mut long_lived)));
        for _ in 0..2 * MAX_RX_SENDERS_PER_REGION {
            assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
        }
        for i in 0..1000 {
            assert!(relayed(&mut rx, &relay_frame(&mut long_lived)));
            if i % 10 == 0 {
                assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
            }
        }
    }

    #[test]
    fn overflowing_retired_senders_still_cannot_replay_delivered_frames() {
        let mut rx = relay_router(2);
        let (delivered, held_back) = retire_delivered_sender(&mut rx);
        for _ in 0..MAX_RETIRED_SENDERS_PER_REGION {
            assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
        }
        let state = &rx.region_peers[&1].rx;
        let sender = relay_sender(&delivered);
        assert_eq!(state.retired.len(), MAX_RETIRED_SENDERS_PER_REGION);
        assert!(!state.live.contains_key(&sender));
        assert!(!state.retired.contains_key(&sender));
        assert!(!relayed(&mut rx, &delivered));
        assert!(relayed(&mut rx, &held_back));
        assert!(!relayed(&mut rx, &held_back));
        assert!(!relayed(&mut rx, &delivered));
        assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
    }

    #[test]
    fn edges_sharing_a_region_never_repeat_a_subkey_and_nonce() {
        let mut a = relay_router(1);
        let mut b = relay_router(1);
        assert_ne!(a.region_peers[&2].tx.sender, b.region_peers[&2].tx.sender);
        let a: HashSet<_> = (0..100)
            .map(|_| relay_key_nonce(&relay_frame(&mut a)))
            .collect();
        let b: HashSet<_> = (0..100)
            .map(|_| relay_key_nonce(&relay_frame(&mut b)))
            .collect();
        assert_eq!(a.len(), 100);
        assert_eq!(b.len(), 100);
        assert!(a.is_disjoint(&b));
    }

    #[test]
    fn relay_rejects_immediate_and_aged_duplicate_until_receiver_restart() {
        let mut tx = relay_router(1);
        let mut rx = relay_router(2);
        let first = relay_frame(&mut tx);
        assert!(relayed(&mut rx, &first));
        assert!(!relayed(&mut rx, &first));
        for _ in 0..200 {
            assert!(relayed(&mut rx, &relay_frame(&mut tx)));
        }
        assert!(!relayed(&mut rx, &first));
        assert_eq!(rx.metrics.hairpin_replay_rejects, 2);
        let mut restarted = relay_router(2);
        assert!(relayed(&mut restarted, &first));
        assert!(!relayed(&mut restarted, &first));
    }

    #[test]
    fn relay_tampering_is_counted_without_admitting_sender() {
        let mut rx = relay_router(2);
        let mut tx = relay_router(1);
        set_relay_sender(&mut tx, [7; 16], 100);
        let good = relay_frame(&mut tx);
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 1;
            assert!(!relayed(&mut rx, &bad), "offset {i}");
            assert_eq!(
                rx.metrics.hairpin_auth_failures,
                (i + 1) as u64,
                "offset {i}"
            );
            let state = &rx.region_peers[&1].rx;
            assert!(state.live.is_empty() && state.retired.is_empty());
            assert_eq!((state.floor, state.clock), (0, 0));
        }
        let mut downgraded = good.clone();
        assert_eq!(downgraded[4], 2);
        downgraded[4] = 1;
        assert_eq!(
            peek_hairpin_meta(&downgraded),
            Err(crate::tunnel::HairpinError::Wire(
                rvisor_protocol::WireError::UnsupportedVersion(1)
            ))
        );
        assert!(matches!(
            rx.handle_inter_region_frame(&downgraded, Instant::now()),
            InterRegionAction::Dropped(_)
        ));
        assert!(relayed(&mut rx, &good));
    }

    #[test]
    fn relay_garbage_tag_flood_preserves_live_and_retired_state() {
        let mut tx = relay_router(1);
        let mut rx = relay_router(2);
        let first = relay_frame(&mut tx);
        assert!(relayed(&mut rx, &first));
        let retired_frame = relay_frame(&mut relay_router(1));
        assert!(relayed(&mut rx, &retired_frame));
        for _ in 0..MAX_RX_SENDERS_PER_REGION {
            assert!(relayed(&mut rx, &relay_frame(&mut relay_router(1))));
        }
        let live_frame = relay_frame(&mut tx);
        assert!(relayed(&mut rx, &live_frame));
        let before = &rx.region_peers[&1].rx;
        let retired = before.retired.clone();
        let floor = before.floor;
        let clock = before.clock;
        let mut bad = live_frame.clone();
        *bad.last_mut().unwrap() ^= 1;
        for _ in 0..512 {
            SystemRandom::new().fill(&mut bad[50..66]).unwrap();
            assert_eq!(
                rx.handle_inter_region_frame(&bad, Instant::now()),
                InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
            );
        }
        let after = &rx.region_peers[&1].rx;
        assert_eq!(after.live.len(), MAX_RX_SENDERS_PER_REGION);
        assert!(after.live.contains_key(&relay_sender(&live_frame)));
        assert_eq!((after.floor, after.clock), (floor, clock));
        assert_eq!(after.retired, retired);
        assert!(relayed(&mut rx, &relay_frame(&mut tx)));
        assert!(!relayed(&mut rx, &first));
    }

    #[test]
    fn relay_tampered_frame_from_a_known_sender_leaves_its_window() {
        let mut tx = relay_router(1);
        let mut rx = relay_router(2);
        assert!(relayed(&mut rx, &relay_frame(&mut tx)));
        let held_back = relay_frame(&mut tx);
        let ahead = (0..300).map(|_| relay_frame(&mut tx)).last().unwrap();
        let mut bad = ahead.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(
            rx.handle_inter_region_frame(&bad, Instant::now()),
            InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
        );
        assert!(relayed(&mut rx, &held_back));
        assert!(relayed(&mut rx, &ahead));
    }

    #[test]
    fn relay_sequence_seed_clamps_the_clock() {
        let max = RELAY_SEQ_LIMIT / 2;
        for (clock, expected) in [
            (0, 1),
            (1, 1),
            (12345, 12345),
            (max, max),
            (RELAY_SEQ_LIMIT, max),
            (u64::MAX, max),
        ] {
            assert_eq!(relay_sequence_seed(u128::from(clock)), expected);
        }
        assert_eq!(relay_sequence_seed(u128::MAX), max);
    }

    #[test]
    fn relay_sequence_limit_rotates_identity_and_subkey() {
        let mut tx = relay_router(1);
        let mut rx = relay_router(2);
        tx.region_peers.get_mut(&2).unwrap().tx.seq = RELAY_SEQ_LIMIT - 1;
        let old_key = tx.region_peers[&2].tx.subkey;
        let last = relay_frame(&mut tx);
        let rotated = relay_frame(&mut tx);
        let next = relay_frame(&mut tx);
        let a = peek_hairpin_meta(&last).unwrap();
        let b = peek_hairpin_meta(&rotated).unwrap();
        let c = peek_hairpin_meta(&next).unwrap();
        assert_eq!(a.seq, RELAY_SEQ_LIMIT - 1);
        assert!(b.seq < RELAY_SEQ_LIMIT);
        assert_ne!(a.sender, b.sender);
        assert!(tx.region_peers[&2].tx.subkey != old_key);
        assert_eq!(b.sender, c.sender);
        assert_eq!(b.seq + 1, c.seq);
        for f in [&last, &rotated, &next] {
            assert!(relayed(&mut rx, f));
            assert!(!relayed(&mut rx, f));
        }
    }

    #[test]
    fn relay_changes_sender_only_on_transmit_key_or_id_update() {
        let mut tx = relay_router(1);
        let first = relay_frame(&mut tx);
        let mut peer = relay_peer(1);
        peer.rx_key[1] ^= 1;
        tx.try_add_remote_region_peer(peer.clone()).unwrap();
        let second = relay_frame(&mut tx);
        assert_eq!(relay_sender(&first), relay_sender(&second));
        assert_eq!(
            peek_hairpin_meta(&first).unwrap().seq + 1,
            peek_hairpin_meta(&second).unwrap().seq
        );
        peer.tx_key[1] ^= 1;
        tx.try_add_remote_region_peer(peer.clone()).unwrap();
        let third = relay_frame(&mut tx);
        assert_ne!(relay_sender(&second), relay_sender(&third));
        peer.key_id += 1;
        tx.try_add_remote_region_peer(peer).unwrap();
        assert_ne!(relay_sender(&third), relay_sender(&relay_frame(&mut tx)));
        assert!(matches!(
            tx.try_add_remote_region_peer(relay_peer(1)),
            Err(PeerRegistrationError::RetiredKeyReused { .. })
        ));
    }

    #[test]
    fn relay_refuses_flat_regional_key_envelope() {
        let good = relay_frame(&mut relay_router(1));
        let meta = peek_hairpin_meta(&good).unwrap();
        let subkey = derive_relay_subkey(&KEY_1_TO_2, 1, 2, meta.key_id, &meta.sender);
        let mut plaintext = open_relay_payload(&good, &meta, &subkey).unwrap();
        let mut old = meta.header.encode().unwrap().to_vec();
        let nonce = [7; 12];
        old.extend_from_slice(&meta.key_id.to_le_bytes());
        old.extend_from_slice(&[0; 2]);
        old.extend_from_slice(&nonce);
        let tag = crate::crypto::aead_seal_in_place(&KEY_1_TO_2, &nonce, &old, &mut plaintext);
        old.extend(plaintext);
        old.extend(tag);
        let mut rx = relay_router(2);
        assert_eq!(
            rx.handle_inter_region_frame(&old, Instant::now()),
            InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
        );
    }

    #[test]
    fn relay_refuses_regional_key_tag_for_unknown_and_live_senders() {
        let mut tx = relay_router(1);
        let mut rx = relay_router(2);
        let first = relay_frame(&mut tx);
        let next = relay_frame(&mut tx);
        let meta = peek_hairpin_meta(&next).unwrap();
        let mut payload = open_relay_payload(&next, &meta, &tx.region_peers[&2].tx.subkey).unwrap();
        let aad_len = TunnelHeader::WIRE_LEN + RelayEnvelopePrefix::WIRE_LEN;
        let mut forged = next[..aad_len].to_vec();
        let tag = crate::crypto::aead_seal_in_place(
            &KEY_1_TO_2,
            &meta.prefix().nonce(),
            &forged,
            &mut payload,
        );
        forged.extend(payload);
        forged.extend(tag);
        assert_eq!(peek_hairpin_meta(&forged).unwrap(), meta);

        for known in [false, true] {
            if known {
                assert!(relayed(&mut rx, &first));
            }
            let before = rx.region_peers[&1].rx.clone();
            assert_eq!(before.live.contains_key(&meta.sender), known);
            assert_eq!(
                rx.handle_inter_region_frame(&forged, Instant::now()),
                InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
            );
            assert!(rx.region_peers[&1].rx == before);
        }
        assert!(relayed(&mut rx, &next));
    }

    #[test]
    fn loopback_wakeup_addr_rewrites_unspecified_to_localhost() {
        assert_eq!(
            loopback_wakeup_addr("0.0.0.0:4500".parse().unwrap()),
            "127.0.0.1:4500".parse().unwrap()
        );
        assert_eq!(
            loopback_wakeup_addr("[::]:4500".parse().unwrap()),
            "[::1]:4500".parse().unwrap()
        );
        assert_eq!(
            loopback_wakeup_addr("127.0.0.1:4500".parse().unwrap()),
            "127.0.0.1:4500".parse().unwrap()
        );
    }

    #[test]
    fn edge_udp_node_shuts_down_promptly_when_idle_and_with_active_holds() {
        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        let job_id = JobId::new(1, 77);
        let dst_ip = Ipv4Addr::new(198, 51, 100, 77);
        dir.set_dedicated_ip(IpAddr::V4(dst_ip), LookupResult::Found(job_id));
        dir.set_location(job_id, LookupResult::Pending);

        let router = EdgeRouter::new(
            EdgeRouterConfig {
                local_region_id: 1,
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir.clone(),
        );
        let mut node = EdgeUdpNode::spawn(
            router,
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            None,
        )
        .expect("spawn EdgeUdpNode");

        // Trigger a cold-lookup hold so the condvar-parked hold timer thread wakes up.
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut pkt = [0u8; 28];
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&28u16.to_be_bytes());
        pkt[9] = 17; // UDP
        pkt[12..16].copy_from_slice(&[203, 0, 113, 1]);
        pkt[16..20].copy_from_slice(&dst_ip.octets());
        sender.send_to(&pkt, node.internet_addr()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        while node.metrics().packets_held == 0 {
            assert!(Instant::now() < deadline, "expected packet to be held");
            thread::sleep(Duration::from_millis(1));
        }

        // Verify shutdown wakes all 4 reactor threads promptly via self-wakeup datagrams + condvar.
        let t0 = Instant::now();
        node.shutdown();
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "EdgeUdpNode::shutdown took too long: {:?}",
            t0.elapsed()
        );
    }

    #[cfg(target_os = "linux")]
    fn read_linux_sysctl_usize(path: &str) -> Option<usize> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    #[test]
    fn edge_udp_node_scales_all_three_socket_buffers_to_4mib_default() {
        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        let router = EdgeRouter::new(EdgeRouterConfig::default(), dir.clone(), dir.clone(), dir);
        let mut node = EdgeUdpNode::spawn(
            router,
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            None,
        )
        .expect("spawn EdgeUdpNode");

        let (eff_recv, eff_send) = node.effective_socket_buffer_sizes();
        assert!(eff_recv > 0, "expected non-zero effective SO_RCVBUF");
        assert!(eff_send > 0, "expected non-zero effective SO_SNDBUF");

        let per_sock = node.effective_socket_buffer_sizes_by_socket();
        for (idx, &(r, s)) in per_sock.iter().enumerate() {
            assert!(r >= eff_recv, "socket {idx} recv {r} < min {eff_recv}");
            assert!(s >= eff_send, "socket {idx} send {s} < min {eff_send}");
        }

        #[cfg(target_os = "linux")]
        {
            const DEFAULT_212K: usize = 212 * 1024;
            if let Some(rmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/rmem_max") {
                let expected_min = DEFAULT_UDP_SOCKET_BUF_BYTES.min(rmem_max);
                for (idx, &(r, _)) in per_sock.iter().enumerate() {
                    assert!(
                        r >= expected_min,
                        "socket {idx} effective SO_RCVBUF ({r}) < min(4 MiB, rmem_max={rmem_max}) = {expected_min}"
                    );
                    if rmem_max > DEFAULT_212K {
                        assert!(
                            r > DEFAULT_212K,
                            "socket {idx} effective SO_RCVBUF ({r}) did not exceed 212 KiB default"
                        );
                    }
                }
            }
            if let Some(wmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/wmem_max") {
                let expected_min = DEFAULT_UDP_SOCKET_BUF_BYTES.min(wmem_max);
                for (idx, &(_, s)) in per_sock.iter().enumerate() {
                    assert!(
                        s >= expected_min,
                        "socket {idx} effective SO_SNDBUF ({s}) < min(4 MiB, wmem_max={wmem_max}) = {expected_min}"
                    );
                    if wmem_max > DEFAULT_212K {
                        assert!(
                            s > DEFAULT_212K,
                            "socket {idx} effective SO_SNDBUF ({s}) did not exceed 212 KiB default"
                        );
                    }
                }
            }
        }

        node.shutdown();
    }

    #[test]
    fn edge_udp_node_custom_and_oversized_socket_buffers_never_fail() {
        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        let router = EdgeRouter::new(
            EdgeRouterConfig {
                udp_recv_buf_bytes: 512 * 1024 * 1024,
                udp_send_buf_bytes: 512 * 1024 * 1024,
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir,
        );
        let mut node = EdgeUdpNode::spawn(
            router,
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            None,
        )
        .expect("oversized SO_RCVBUF/SO_SNDBUF request must degrade gracefully");
        let (eff_recv, eff_send) = node.effective_socket_buffer_sizes();
        assert!(eff_recv > 0);
        assert!(eff_send > 0);
        node.shutdown();
    }

    #[test]
    fn edge_udp_node_tunnel_reactors_deliver_every_worker_flow_in_order() {
        const KEY: [u8; 32] = [0x7A; 32];
        const WORKERS: u16 = 16;
        const ROUNDS: u16 = 10;
        const PER_ROUND: u16 = 8;
        // What a 4 MiB request gets on a host left at the default `rmem_max` (212,992 B).
        const DEFAULT_RMEM_MAX: usize = 212_992;
        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        let router = EdgeRouter::new(
            EdgeRouterConfig {
                intra_region_key: Some(KEY),
                tunnel_rx_threads: 4,
                udp_recv_buf_bytes: DEFAULT_RMEM_MAX,
                udp_send_buf_bytes: DEFAULT_RMEM_MAX,
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir,
        );
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        configure_udp_socket_buffers(&peer, DEFAULT_RMEM_MAX, 0);
        peer.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let lo: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut node = EdgeUdpNode::spawn(router, lo, lo, lo, Some(peer.local_addr().unwrap()))
            .expect("spawn EdgeUdpNode");

        let workers: Vec<UdpSocket> = (0..WORKERS)
            .map(|_| UdpSocket::bind("127.0.0.1:0").unwrap())
            .collect();
        let hdr = TunnelHeader::data(
            JobId::new(1, 9),
            7,
            PlacementEpoch(1),
            1,
            1,
            TunnelFlags::NONE,
            0,
        );
        let mut frame = Vec::new();
        let mut next = [0u16; WORKERS as usize];
        let mut received = [0u16; WORKERS as usize];
        let mut reordered = 0u32;
        let mut buf = [0u8; 2048];
        for round in 0..ROUNDS {
            for seq in round * PER_ROUND..(round + 1) * PER_ROUND {
                for (w, sock) in (0..WORKERS).zip(&workers) {
                    let inner = crate::packet::build_ipv4_udp_packet(
                        Ipv4Addr::new(198, 51, 100, 9),
                        Ipv4Addr::new(203, 0, 113, 9),
                        2000 + w,
                        4000,
                        &seq.to_be_bytes(),
                    );
                    encode_intra_region_frame_into(&hdr, &inner, Some(&KEY), &mut frame).unwrap();
                    sock.send_to(&frame, node.tunnel_addr()).unwrap();
                }
            }
            // 8 frames per flow in flight can reorder; 128 per round stay far below the
            // clamped buffers (about 440 of these datagrams fit).
            let want = (round + 1) * PER_ROUND;
            let deadline = Instant::now() + Duration::from_secs(2);
            while received.iter().any(|&n| n < want) && Instant::now() < deadline {
                let Ok(n) = peer.recv(&mut buf) else {
                    continue;
                };
                assert_eq!(n, 30);
                let w = (u16::from_be_bytes([buf[20], buf[21]]) - 2000) as usize;
                let got = u16::from_be_bytes([buf[28], buf[29]]);
                received[w] += 1;
                if got < next[w] {
                    reordered += 1;
                } else {
                    next[w] = got + 1;
                }
            }
        }
        let lost: u32 = received
            .iter()
            .map(|&n| u32::from(ROUNDS * PER_ROUND - n))
            .sum();
        assert_eq!((lost, reordered), (0, 0), "lost and reordered frames");

        let t0 = Instant::now();
        node.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn send_coalesced_keeps_order_and_sizes_with_and_without_gso() {
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        configure_udp_socket_buffers(&rx, DEFAULT_UDP_SOCKET_BUF_BYTES, 0);
        rx.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let dst = rx.local_addr().unwrap();
        // Runs longer than one send may carry, size changes, short packets closing runs.
        let lens: Vec<usize> = (0..300)
            .map(|i| match i % 100 {
                0..=69 => 1000,
                70 => 20,
                71..=89 => 500,
                _ => 1 + i % 7,
            })
            .collect();
        let packets: Vec<Vec<u8>> = lens
            .iter()
            .enumerate()
            .map(|(i, &l)| {
                let mut p = vec![0u8; l.max(2)];
                p[..2].copy_from_slice(&(i as u16).to_be_bytes());
                p
            })
            .collect();
        for start_ok in [true, false] {
            let (mut buf, mut ok) = (Vec::new(), start_ok);
            send_coalesced(&tx, dst, &packets, &mut buf, &mut ok);
            let mut got = Vec::new();
            let mut b = [0u8; 2048];
            while let Ok(n) = rx.recv(&mut b) {
                got.push((u16::from_be_bytes([b[0], b[1]]), n));
                if got.len() == packets.len() {
                    break;
                }
            }
            let want: Vec<(u16, usize)> = packets
                .iter()
                .enumerate()
                .map(|(i, p)| (i as u16, p.len()))
                .collect();
            assert_eq!(got, want, "gso_ok={start_ok}");
        }
    }

    #[test]
    fn udp_gro_refused_is_reported_not_fatal() {
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let fd = std::os::fd::AsFd::as_fd(&tcp).try_clone_to_owned().unwrap();
        assert!(!enable_udp_gro(&UdpSocket::from(fd)));
    }

    #[cfg(target_os = "linux")]
    mod udp_offload {
        use super::*;

        const GRO_KEY: [u8; 32] = [0x5C; 32];

        fn gro_edge(gro: bool) -> (EdgeUdpNode, UdpSocket) {
            gso_edge(gro, false)
        }

        fn gso_edge(gro: bool, internet_gso: bool) -> (EdgeUdpNode, UdpSocket) {
            let dir = Arc::new(InMemoryDirectory::new(1024, 64));
            let router = EdgeRouter::new(
                EdgeRouterConfig {
                    intra_region_key: Some(GRO_KEY),
                    tunnel_rx_gro: gro,
                    internet_tx_gso: internet_gso,
                    ..EdgeRouterConfig::default()
                },
                dir.clone(),
                dir.clone(),
                dir,
            );
            let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
            configure_udp_socket_buffers(&peer, DEFAULT_UDP_SOCKET_BUF_BYTES, 0);
            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let lo: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let node = EdgeUdpNode::spawn(router, lo, lo, lo, Some(peer.local_addr().unwrap()))
                .expect("spawn EdgeUdpNode");
            (node, peer)
        }

        // One RVTN datagram whose inner UDP payload is `seq` padded to `len` bytes.
        fn gro_frame(seq: u16, len: usize) -> Vec<u8> {
            let hdr = TunnelHeader::data(
                JobId::new(1, 9),
                7,
                PlacementEpoch(1),
                1,
                1,
                TunnelFlags::NONE,
                0,
            );
            let mut body = vec![0xA5; len];
            body[..2].copy_from_slice(&seq.to_be_bytes());
            let inner = crate::packet::build_ipv4_udp_packet(
                Ipv4Addr::new(198, 51, 100, 9),
                Ipv4Addr::new(203, 0, 113, 9),
                2000,
                4000,
                &body,
            );
            let mut frame = Vec::new();
            encode_intra_region_frame_into(&hdr, &inner, Some(&GRO_KEY), &mut frame).unwrap();
            frame
        }

        // One UDP_SEGMENT send of `frames` laid end to end, segment size the first frame's.
        fn gso_send(sock: &UdpSocket, dst: SocketAddr, frames: &[Vec<u8>]) {
            use nix::sys::socket::{ControlMessage, MsgFlags, SockaddrStorage, sendmsg};
            use std::os::fd::AsRawFd;
            let seg = frames[0].len() as u16;
            let buf = frames.concat();
            sendmsg(
                sock.as_raw_fd(),
                &[io::IoSlice::new(&buf)],
                &[ControlMessage::UdpGsoSegments(&seg)],
                MsgFlags::empty(),
                Some(&SockaddrStorage::from(dst)),
            )
            .expect("UDP_SEGMENT send");
        }

        fn gro_seqs(peer: &UdpSocket, want: usize) -> Vec<u16> {
            gro_seqs_and_lens(peer, want)
                .into_iter()
                .map(|(s, _)| s)
                .collect()
        }

        fn gro_seqs_and_lens(peer: &UdpSocket, want: usize) -> Vec<(u16, usize)> {
            let mut buf = [0u8; 2048];
            let mut got = Vec::new();
            while got.len() < want {
                let Ok(n) = peer.recv(&mut buf) else {
                    break;
                };
                assert!(n >= 30);
                got.push((u16::from_be_bytes([buf[28], buf[29]]), n));
            }
            got
        }

        #[test]
        fn internet_gso_sends_every_packet_in_order_with_its_size() {
            let (mut node, peer) = gso_edge(true, true);
            let switch = UdpSocket::bind("127.0.0.1:0").unwrap();
            let dst = node.tunnel_addr();
            let mut frames: Vec<Vec<u8>> = (0..40).map(|i| gro_frame(i, 1264)).collect();
            frames.push(gro_frame(40, 100));
            gso_send(&switch, dst, &frames);
            let sizes = [64usize, 64, 1264, 1264, 300, 300, 300, 10, 1264];
            for (i, &len) in sizes.iter().enumerate() {
                switch
                    .send_to(&gro_frame(100 + i as u16, len), dst)
                    .unwrap();
            }
            let mut want: Vec<(u16, usize)> = (0..41)
                .map(|i| (i, 28 + if i == 40 { 100 } else { 1264 }))
                .collect();
            want.extend(
                sizes
                    .iter()
                    .enumerate()
                    .map(|(i, &l)| (100 + i as u16, 28 + l)),
            );
            assert_eq!(gro_seqs_and_lens(&peer, want.len()), want);
            node.shutdown();
        }

        #[test]
        fn gro_reactor_verifies_every_coalesced_segment_and_keeps_order() {
            let (mut node, peer) = gro_edge(true);
            assert!(node.tunnel_rx_gro_enabled());
            let switch = UdpSocket::bind("127.0.0.1:0").unwrap();
            let dst = node.tunnel_addr();

            // 40 full segments and a short last one, in one send.
            let mut frames: Vec<Vec<u8>> = (0..40).map(|i| gro_frame(i, 1264)).collect();
            frames.push(gro_frame(40, 100));
            gso_send(&switch, dst, &frames);
            assert_eq!(gro_seqs(&peer, 41), (0..41).collect::<Vec<u16>>());

            // A tampered segment in the middle of a coalesced receive: only it is dropped.
            let mut frames: Vec<Vec<u8>> = (100..120).map(|i| gro_frame(i, 1264)).collect();
            let mid = frames[7].len() / 2;
            frames[7][mid] ^= 0x01;
            gso_send(&switch, dst, &frames);
            let want: Vec<u16> = (100..120).filter(|&s| s != 107).collect();
            assert_eq!(gro_seqs(&peer, want.len()), want);

            // Mixed sizes, sent one datagram at a time, as a switch without UDP_SEGMENT does.
            for (i, len) in [64usize, 1264, 300, 1264, 1264, 10].into_iter().enumerate() {
                switch
                    .send_to(&gro_frame(200 + i as u16, len), dst)
                    .unwrap();
            }
            assert_eq!(gro_seqs(&peer, 6), (200..206).collect::<Vec<u16>>());
            assert!(gro_seqs(&peer, 1).is_empty(), "nothing extra delivered");
            node.shutdown();
        }

        #[test]
        fn reactor_without_gro_still_takes_a_segmented_send() {
            let (mut node, peer) = gro_edge(false);
            assert!(!node.tunnel_rx_gro_enabled());
            let switch = UdpSocket::bind("127.0.0.1:0").unwrap();
            let frames: Vec<Vec<u8>> = (0..30).map(|i| gro_frame(i, 1264)).collect();
            gso_send(&switch, node.tunnel_addr(), &frames);
            assert_eq!(gro_seqs(&peer, 30), (0..30).collect::<Vec<u16>>());
            node.shutdown();
        }
    }

    #[test]
    fn extra_tunnel_sockets_are_close_on_exec() {
        let first = UdpSocket::bind("127.0.0.1:0").unwrap();
        rustix::net::sockopt::set_socket_reuseport(&first, true).unwrap();
        let extra = bind_reuseport_udp(first.local_addr().unwrap()).unwrap();
        assert_eq!(extra.local_addr().unwrap(), first.local_addr().unwrap());
        let flags = rustix::io::fcntl_getfd(&extra).unwrap();
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
    }

    #[test]
    fn edge_ingress_config_validate_rejects_overlapping_prefixes_and_mismatched_addr() {
        let mut cfg = EdgeRouterConfig::default();
        assert!(cfg.validate().is_ok());

        cfg.edge_ingress_addr = Some(Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1));
        assert!(cfg.validate().is_ok());

        let mut bad_addr = cfg.clone();
        bad_addr.edge_ingress_addr = Some(Ipv6Addr::new(0xfd00, 0x7276, 0x0009, 0, 0, 0, 0, 1));
        assert!(bad_addr.validate().is_err());

        let mut dup_data = cfg.clone();
        dup_data.edge_ingress_prefix_48 = dup_data.data_prefix_48;
        assert!(dup_data.validate().is_err());

        let mut dup_ctrl = cfg.clone();
        dup_ctrl.edge_ingress_prefix_48 = dup_ctrl.control_prefix_48;
        assert!(dup_ctrl.validate().is_err());
    }

    #[test]
    fn route_edge_ingress_packet_routes_to_located_worker_and_internet_path_drops_data_prefix() {
        let job_id = JobId::new(3, 77);
        let sandbox_ip = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id);
        let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
        let other_src = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 2);
        let worker_addr: SocketAddr = "127.0.0.1:41000".parse().unwrap();
        let key = [0x44u8; 32];

        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        dir.set_location(
            job_id,
            LookupResult::Found(SandboxLocation {
                job_id,
                worker_id: 9,
                worker_addr,
                epoch: PlacementEpoch(5),
                network_id: 555,
                region_id: 1,
            }),
        );

        let mut router = EdgeRouter::new(
            EdgeRouterConfig {
                local_region_id: 1,
                edge_ingress_addr: Some(ingress_addr),
                intra_region_key: Some(key),
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir.clone(),
        );
        let now = Instant::now();

        // 1. Valid packet from ingress_addr -> sandbox data IP routes with EDGE_INGRESS.
        let pkt = crate::packet::build_ipv6_packet(
            ingress_addr,
            sandbox_ip,
            crate::packet::IPPROTO_TCP,
            &[0u8; 20],
        );
        let mut frame = Vec::new();
        let outcome = router
            .route_edge_ingress_packet_fast(&pkt, now, &mut frame)
            .expect("edge ingress should claim data_prefix_48 destination");
        assert_eq!(
            outcome,
            FastRouteOutcome::ForwardToWorker {
                worker_id: 9,
                worker_addr,
                job_id,
                epoch: PlacementEpoch(5),
            }
        );
        let (hdr, inner) = decode_intra_region_frame(&frame, Some(&key)).unwrap();
        assert_eq!(hdr.msg_type, TunnelMessageType::Data);
        assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
        assert!(hdr.flags.contains(TunnelFlags::AUTHENTICATED));
        assert_eq!(hdr.job_id, job_id);
        assert_eq!(hdr.network_id, 555);
        assert_eq!(hdr.epoch, PlacementEpoch(5));
        assert_eq!(inner, pkt.as_slice());
        assert_eq!(router.metrics().edge_ingress_routed, 1);

        // 2. Packet to data_prefix_48 from any other source is dropped with its own drop reason.
        let wrong_src_pkt = crate::packet::build_ipv6_packet(
            other_src,
            sandbox_ip,
            crate::packet::IPPROTO_TCP,
            &[0u8; 20],
        );
        let drop_outcome = router
            .route_edge_ingress_packet_fast(&wrong_src_pkt, now, &mut frame)
            .expect("edge ingress must handle data_prefix_48 destination");
        assert_eq!(
            drop_outcome,
            FastRouteOutcome::Dropped(DropReason::InvalidEdgeIngressSource)
        );
        assert_eq!(router.metrics().edge_ingress_source_drops, 1);

        // 3. IPv4 packets, short packets, and IPv6 packets to non-data-prefix destinations
        // return None so existing routing handles them without a second parse.
        let v4_pkt = crate::packet::build_ipv4_tcp_packet(
            Ipv4Addr::new(198, 51, 100, 1),
            Ipv4Addr::new(203, 0, 113, 10),
            40000,
            443,
            1,
            0,
            0x02,
            &DEFAULT_DATA_PREFIX_48,
        );
        assert!(
            router
                .route_edge_ingress_packet_fast(&v4_pkt, now, &mut frame)
                .is_none()
        );
        assert!(
            router
                .route_edge_ingress_packet_fast(&pkt[..39], now, &mut frame)
                .is_none()
        );
        let external_v6: Ipv6Addr = "2001:db8::99".parse().unwrap();
        let ext_pkt = crate::packet::build_ipv6_packet(
            ingress_addr,
            external_v6,
            crate::packet::IPPROTO_TCP,
            &[0u8; 20],
        );
        assert!(
            router
                .route_edge_ingress_packet_fast(&ext_pkt, now, &mut frame)
                .is_none()
        );

        // 4. Internet-facing path MUST STILL drop a data-prefix destination.
        assert_eq!(
            router.route_internet_packet(&pkt, now),
            RouteAction::Dropped(DropReason::DedicatedIpNotFound)
        );
        assert_eq!(
            router.route_internet_packet_fast(&pkt, now, &mut frame),
            FastRouteOutcome::Dropped(DropReason::DedicatedIpNotFound)
        );

        // 5. EdgeUdpNode internet socket also drops a data-prefix destination.
        let worker_sink = UdpSocket::bind("127.0.0.1:0").unwrap();
        worker_sink
            .set_read_timeout(Some(Duration::from_millis(80)))
            .unwrap();
        dir.set_location(
            job_id,
            LookupResult::Found(SandboxLocation {
                job_id,
                worker_id: 9,
                worker_addr: worker_sink.local_addr().unwrap(),
                epoch: PlacementEpoch(5),
                network_id: 555,
                region_id: 1,
            }),
        );
        let udp_router = EdgeRouter::new(
            EdgeRouterConfig {
                local_region_id: 1,
                edge_ingress_addr: Some(ingress_addr),
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir.clone(),
        );
        let mut udp_node = EdgeUdpNode::spawn(
            udp_router,
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            None,
        )
        .unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(&pkt, udp_node.internet_addr()).unwrap();
        let mut sink_buf = [0u8; 256];
        assert!(
            worker_sink.recv_from(&mut sink_buf).is_err(),
            "EdgeUdpNode internet path must not forward data-prefix packets"
        );
        udp_node.shutdown();

        // 6. edge_ingress_addr: None disables edge-ingress routing completely.
        let mut disabled_router =
            EdgeRouter::new(EdgeRouterConfig::default(), dir.clone(), dir.clone(), dir);
        assert!(
            disabled_router
                .route_edge_ingress_packet_fast(&pkt, now, &mut frame)
                .is_none()
        );
    }

    #[test]
    fn worker_edge_ingress_reply_validation() {
        let job_a = JobId::new(1, 10);
        let job_b = JobId::new(1, 20);
        let ip_a = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_a);
        let ip_b = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_b);
        let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 7);
        let other_edge = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 8);
        let key = [0x66u8; 32];

        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        let mut router = EdgeRouter::new(
            EdgeRouterConfig {
                local_region_id: 1,
                edge_ingress_addr: Some(ingress_addr),
                intra_region_key: Some(key),
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir.clone(),
        );
        let now = Instant::now();

        let encode_reply = |job_id: JobId, flags: TunnelFlags, inner: &[u8]| {
            let hdr = TunnelHeader::data(
                job_id,
                100,
                PlacementEpoch(1),
                1,
                1,
                flags,
                inner.len() as u32,
            );
            let mut out = Vec::new();
            encode_intra_region_frame_into(&hdr, inner, Some(&key), &mut out).unwrap();
            out
        };

        // 1. Right job_id, right inner source, right inner destination, EDGE_INGRESS set -> accepted.
        use rvisor_worker_switch::{build_ipv6_tcp_packet, tcp_flags};
        let tcp = |src, dst, flags, data: &[u8]| {
            build_ipv6_tcp_packet(src, dst, 80, 40000, 1, 2, flags, 1024, data)
        };
        let good_inner = tcp(ip_a, ingress_addr, tcp_flags::ACK, b"reply");
        let good_frame = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &good_inner);
        assert_eq!(
            router.handle_worker_frame(&good_frame, now),
            WorkerControlAction::EmitEdgeIngressReply {
                payload: good_inner.clone(),
            }
        );
        assert_eq!(router.metrics().edge_ingress_replies_accepted, 1);
        assert_eq!(router.metrics().edge_ingress_reply_drops, 0);

        // 2. Wrong job_id (header claims job_b, inner source is job_a) -> dropped.
        let wrong_job = encode_reply(job_b, TunnelFlags::EDGE_INGRESS, &good_inner);
        assert_eq!(
            router.handle_worker_frame(&wrong_job, now),
            WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
        );
        assert_eq!(router.metrics().edge_ingress_reply_drops, 1);

        // 3. Wrong inner source (ip_b under job_a) -> dropped.
        let wrong_src_inner = tcp(ip_b, ingress_addr, tcp_flags::ACK, b"reply");
        let wrong_src = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &wrong_src_inner);
        assert_eq!(
            router.handle_worker_frame(&wrong_src, now),
            WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
        );
        assert_eq!(router.metrics().edge_ingress_reply_drops, 2);

        // 4. Wrong inner destination (another edge's address) -> dropped.
        let wrong_dst_inner = tcp(ip_a, other_edge, tcp_flags::ACK, b"reply");
        let wrong_dst = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &wrong_dst_inner);
        assert_eq!(
            router.handle_worker_frame(&wrong_dst, now),
            WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
        );
        assert_eq!(router.metrics().edge_ingress_reply_drops, 3);

        // 5. IPv4 inner packet carrying EDGE_INGRESS -> dropped.
        let ipv4_inner = crate::packet::build_ipv4_tcp_packet(
            Ipv4Addr::new(198, 51, 100, 10),
            Ipv4Addr::new(203, 0, 113, 1),
            80,
            40000,
            1,
            2,
            0x10,
            &[],
        );
        let v4_frame = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &ipv4_inner);
        assert_eq!(
            router.handle_worker_frame(&v4_frame, now),
            WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
        );
        assert_eq!(router.metrics().edge_ingress_reply_drops, 4);

        // 6. Flag missing -> handled as today (EmitToInternet; outbound ownership still rejects it).
        let unflagged = encode_reply(job_a, TunnelFlags::EGRESS_OUTBOUND, &good_inner);
        assert_eq!(
            router.handle_worker_frame(&unflagged, now),
            WorkerControlAction::EmitToInternet {
                payload: good_inner.clone(),
            }
        );
        assert!(
            !crate::tun_uplink::validate_outbound_egress_ownership(
                job_a,
                &good_inner,
                dir.as_ref(),
                Some(dir.as_ref()),
            ),
            "unflagged private-IPv6 reply must still be rejected by outbound ownership check"
        );

        let invoking_packet = tcp(ingress_addr, ip_a, tcp_flags::ACK, b"request");
        let mut wrong_version = invoking_packet.clone();
        wrong_version[0] = 0x40;
        let unrelated = tcp(other_edge, ip_b, tcp_flags::ACK, b"request");
        let quoted_icmp = |kind| {
            crate::packet::build_ipv6_packet(
                ingress_addr,
                ip_a,
                crate::packet::IPPROTO_ICMPV6,
                &[kind, 0, 0, 0, 0, 0, 0, 0],
            )
        };
        let icmp = |kind, quote: &[u8], len| {
            use rvisor_kernel_net::wire::{icmpv6_checksum, ip::IpAddrBytes};

            let mut msg = vec![kind, 0, 0, 0, 0, 0, 0, 0];
            if kind == 2 {
                msg[4..8].copy_from_slice(&1280u32.to_be_bytes());
            }
            msg.extend_from_slice(quote);
            msg.truncate(len);
            let sum = icmpv6_checksum(
                &IpAddrBytes::from_v6(ip_a),
                &IpAddrBytes::from_v6(ingress_addr),
                &msg,
            );
            msg[2..4].copy_from_slice(&sum.to_be_bytes());
            crate::packet::build_ipv6_packet(
                ip_a,
                ingress_addr,
                crate::packet::IPPROTO_ICMPV6,
                &msg,
            )
        };
        for inner in [
            tcp(ip_a, ingress_addr, tcp_flags::SYN, &[]),
            rvisor_worker_switch::build_ipv6_udp_packet(ip_a, ingress_addr, 80, 40000, b"udp"),
            icmp(128, &[], 8),
            icmp(129, &[], 8),
            icmp(2, &[], 4),
            icmp(2, &[], 5),
            icmp(2, &[], 6),
            icmp(2, &[], 7),
            icmp(2, &[], 8),
            icmp(2, &invoking_packet, 8 + 39),
            icmp(2, &wrong_version, 8 + 40),
            icmp(2, &unrelated, 8 + 60),
            icmp(2, &tcp(other_edge, ip_a, tcp_flags::ACK, &[]), 8 + 40),
            icmp(2, &tcp(ingress_addr, ip_b, tcp_flags::ACK, &[]), 8 + 40),
            icmp(2, &quoted_icmp(1), 8 + 41),
            icmp(2, &quoted_icmp(137), 8 + 41),
        ] {
            let before = router.metrics().edge_ingress_reply_drops;
            let frame = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &inner);
            assert_eq!(
                router.handle_worker_frame(&frame, now),
                WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
            );
            assert_eq!(router.metrics().edge_ingress_reply_drops, before + 1);
        }
        for inner in [
            tcp(ip_a, ingress_addr, tcp_flags::SYN | tcp_flags::ACK, &[]),
            tcp(ip_a, ingress_addr, tcp_flags::FIN, &[]),
            tcp(ip_a, ingress_addr, tcp_flags::RST, &[]),
            icmp(1, &invoking_packet, 8 + 40),
            icmp(2, &invoking_packet, 8 + 40),
            icmp(2, &invoking_packet, 8 + invoking_packet.len()),
            icmp(2, &quoted_icmp(1), 8 + 40),
            icmp(2, &quoted_icmp(128), 8 + 41),
            icmp(3, &invoking_packet, 8 + 40),
            icmp(4, &invoking_packet, 8 + 40),
        ] {
            let frame = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &inner);
            assert_eq!(
                router.handle_worker_frame(&frame, now),
                WorkerControlAction::EmitEdgeIngressReply { payload: inner }
            );
        }

        // 7. edge_ingress_addr: None -> EDGE_INGRESS reply is dropped and counted.
        let mut disabled = EdgeRouter::new(
            EdgeRouterConfig {
                local_region_id: 1,
                edge_ingress_addr: None,
                intra_region_key: Some(key),
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir,
        );
        assert_eq!(
            disabled.handle_worker_frame(&good_frame, now),
            WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
        );
        assert_eq!(disabled.metrics().edge_ingress_reply_drops, 1);
    }

    #[test]
    fn edge_ingress_remote_region_dropped_without_hairpin() {
        let job_id = JobId::new(2, 101);
        let sandbox_ip = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id);
        let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
        let key = [0x44u8; 32];

        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        dir.set_location(
            job_id,
            LookupResult::Found(SandboxLocation {
                job_id,
                worker_id: 22,
                worker_addr: "127.0.0.1:42000".parse().unwrap(),
                epoch: PlacementEpoch(3),
                network_id: 777,
                region_id: 2,
            }),
        );

        let mut router = EdgeRouter::new(
            EdgeRouterConfig {
                local_region_id: 1,
                edge_ingress_addr: Some(ingress_addr),
                intra_region_key: Some(key),
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir,
        );
        // Configure a valid remote hairpin peer for region 2 so hairpin would succeed if allowed.
        router
            .try_add_remote_region_peer(RemoteRegionPeer {
                region_id: 2,
                peer_edge_addr: "127.0.0.1:49000".parse().unwrap(),
                key_id: 1,
                tx_key: [0x11u8; 32],
                rx_key: [0x22u8; 32],
            })
            .unwrap();

        let pkt = crate::packet::build_ipv6_packet(
            ingress_addr,
            sandbox_ip,
            crate::packet::IPPROTO_TCP,
            &[0u8; 20],
        );
        let now = Instant::now();
        let mut frame = Vec::new();
        let outcome = router
            .route_edge_ingress_packet_fast(&pkt, now, &mut frame)
            .expect("edge ingress should handle data_prefix_48 destination");
        assert_eq!(
            outcome,
            FastRouteOutcome::Dropped(DropReason::EdgeIngressRemoteRegion)
        );
        assert!(frame.is_empty(), "remote edge ingress must not be sealed");
        assert_eq!(router.metrics().edge_ingress_remote_region_drops, 1);
        assert_eq!(router.metrics().hairpin_return_sent, 0);
        assert_eq!(router.metrics().edge_ingress_routed, 0);
    }

    #[test]
    fn edge_ingress_held_then_resolved_local_preserves_flag() {
        let job_poll = JobId::new(1, 201);
        let job_moved = JobId::new(1, 202);
        let ip_poll = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_poll);
        let ip_moved = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_moved);
        let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 3);
        let worker_addr: SocketAddr = "127.0.0.1:41050".parse().unwrap();
        let key = [0x55u8; 32];

        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        dir.set_location(job_poll, LookupResult::Pending);
        dir.set_location(job_moved, LookupResult::Pending);

        let mut router = EdgeRouter::new(
            EdgeRouterConfig {
                local_region_id: 1,
                edge_ingress_addr: Some(ingress_addr),
                intra_region_key: Some(key),
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir.clone(),
        );
        let now = Instant::now();

        // 1. Hold via pending lookup, then resolve locally via poll_pending_holds.
        let pkt_poll = crate::packet::build_ipv6_packet(
            ingress_addr,
            ip_poll,
            crate::packet::IPPROTO_TCP,
            &[0u8; 20],
        );
        let mut scratch = Vec::new();
        assert_eq!(
            router.route_edge_ingress_packet_fast(&pkt_poll, now, &mut scratch),
            Some(FastRouteOutcome::Held(HoldKey::SandboxLocation(job_poll)))
        );
        assert_eq!(router.metrics().packets_held, 1);
        assert_eq!(router.metrics().edge_ingress_routed, 0);

        dir.set_location(
            job_poll,
            LookupResult::Found(SandboxLocation {
                job_id: job_poll,
                worker_id: 11,
                worker_addr,
                epoch: PlacementEpoch(2),
                network_id: 300,
                region_id: 1,
            }),
        );
        let released = router.poll_pending_holds(now + Duration::from_millis(1));
        assert_eq!(released.len(), 1);
        match &released[0] {
            RouteAction::ForwardToWorker {
                worker_id,
                worker_addr: dst,
                job_id,
                epoch,
                frame,
            } => {
                assert_eq!(*worker_id, 11);
                assert_eq!(*dst, worker_addr);
                assert_eq!(*job_id, job_poll);
                assert_eq!(*epoch, PlacementEpoch(2));
                let (hdr, inner) = decode_intra_region_frame(frame, Some(&key)).unwrap();
                assert_eq!(hdr.msg_type, TunnelMessageType::Data);
                assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
                assert!(hdr.flags.contains(TunnelFlags::AUTHENTICATED));
                assert_eq!(hdr.job_id, job_poll);
                assert_eq!(hdr.network_id, 300);
                assert_eq!(hdr.epoch, PlacementEpoch(2));
                assert_eq!(inner, pkt_poll.as_slice());
            }
            other => panic!("expected ForwardToWorker, got {other:?}"),
        }
        assert_eq!(router.metrics().held_packets_delivered, 1);
        assert_eq!(router.metrics().edge_ingress_remote_region_drops, 0);

        // 2. Hold via pending lookup, then resolve locally via Moved -> release_held_for_sandbox.
        let pkt_moved = crate::packet::build_ipv6_packet(
            ingress_addr,
            ip_moved,
            crate::packet::IPPROTO_TCP,
            &[0u8; 20],
        );
        assert_eq!(
            router.route_edge_ingress_packet_fast(&pkt_moved, now, &mut scratch),
            Some(FastRouteOutcome::Held(HoldKey::SandboxLocation(job_moved)))
        );
        let moved_payload = MovedPayload {
            new_worker_id: 12,
            new_epoch: PlacementEpoch(4),
            new_region_id: 1,
            new_worker_addr: worker_addr,
        }
        .encode();
        let moved_hdr = TunnelHeader {
            version: crate::tunnel::TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Moved,
            flags: TunnelFlags::NONE,
            job_id: job_moved,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 301,
            epoch: PlacementEpoch(4),
            payload_len: moved_payload.len() as u32,
        };
        let mut moved_wire = Vec::new();
        encode_intra_region_frame_into(&moved_hdr, &moved_payload, Some(&key), &mut moved_wire)
            .unwrap();
        match router.handle_worker_frame(&moved_wire, now + Duration::from_millis(1)) {
            WorkerControlAction::MovedApplied {
                job_id,
                new_worker_id,
                new_epoch,
                released_actions,
            } => {
                assert_eq!(job_id, job_moved);
                assert_eq!(new_worker_id, 12);
                assert_eq!(new_epoch, PlacementEpoch(4));
                assert_eq!(released_actions.len(), 1);
                match &released_actions[0] {
                    RouteAction::ForwardToWorker { frame, .. } => {
                        let (hdr, inner) = decode_intra_region_frame(frame, Some(&key)).unwrap();
                        assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
                        assert_eq!(hdr.job_id, job_moved);
                        assert_eq!(hdr.epoch, PlacementEpoch(4));
                        assert_eq!(inner, pkt_moved.as_slice());
                    }
                    other => panic!("expected ForwardToWorker, got {other:?}"),
                }
            }
            other => panic!("expected MovedApplied, got {other:?}"),
        }
        assert_eq!(router.metrics().held_packets_delivered, 2);
        assert_eq!(router.metrics().edge_ingress_remote_region_drops, 0);
    }

    #[test]
    fn edge_ingress_held_then_resolved_remote_dropped() {
        let job_poll = JobId::new(2, 301);
        let job_moved = JobId::new(2, 302);
        let ip_poll = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_poll);
        let ip_moved = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_moved);
        let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 4);
        let key = [0x66u8; 32];

        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        dir.set_location(job_poll, LookupResult::Pending);
        dir.set_location(job_moved, LookupResult::Pending);

        let mut router = EdgeRouter::new(
            EdgeRouterConfig {
                local_region_id: 1,
                edge_ingress_addr: Some(ingress_addr),
                intra_region_key: Some(key),
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir.clone(),
        );
        router
            .try_add_remote_region_peer(RemoteRegionPeer {
                region_id: 2,
                peer_edge_addr: "127.0.0.1:49001".parse().unwrap(),
                key_id: 1,
                tx_key: [0x33u8; 32],
                rx_key: [0x44u8; 32],
            })
            .unwrap();
        let now = Instant::now();

        // 1. Hold via pending lookup, then resolve to remote region via poll_pending_holds.
        let pkt_poll = crate::packet::build_ipv6_packet(
            ingress_addr,
            ip_poll,
            crate::packet::IPPROTO_TCP,
            &[0u8; 20],
        );
        let mut scratch = Vec::new();
        assert_eq!(
            router.route_edge_ingress_packet_fast(&pkt_poll, now, &mut scratch),
            Some(FastRouteOutcome::Held(HoldKey::SandboxLocation(job_poll)))
        );
        dir.set_location(
            job_poll,
            LookupResult::Found(SandboxLocation {
                job_id: job_poll,
                worker_id: 31,
                worker_addr: "127.0.0.1:42050".parse().unwrap(),
                epoch: PlacementEpoch(2),
                network_id: 400,
                region_id: 2,
            }),
        );
        let released = router.poll_pending_holds(now + Duration::from_millis(1));
        assert!(
            released.is_empty(),
            "held remote edge ingress must not be emitted or hairpinned"
        );
        assert_eq!(router.metrics().edge_ingress_remote_region_drops, 1);
        assert_eq!(router.metrics().hairpin_return_sent, 0);
        assert_eq!(router.metrics().edge_ingress_routed, 0);
        assert_eq!(router.metrics().held_packets_delivered, 0);

        // 2. Hold via pending lookup, then resolve to remote region via Moved -> release_held_for_sandbox.
        let pkt_moved = crate::packet::build_ipv6_packet(
            ingress_addr,
            ip_moved,
            crate::packet::IPPROTO_TCP,
            &[0u8; 20],
        );
        assert_eq!(
            router.route_edge_ingress_packet_fast(&pkt_moved, now, &mut scratch),
            Some(FastRouteOutcome::Held(HoldKey::SandboxLocation(job_moved)))
        );
        let moved_payload = MovedPayload {
            new_worker_id: 32,
            new_epoch: PlacementEpoch(5),
            new_region_id: 2,
            new_worker_addr: "127.0.0.1:42051".parse().unwrap(),
        }
        .encode();
        let moved_hdr = TunnelHeader {
            version: crate::tunnel::TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Moved,
            flags: TunnelFlags::NONE,
            job_id: job_moved,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 401,
            epoch: PlacementEpoch(5),
            payload_len: moved_payload.len() as u32,
        };
        let mut moved_wire = Vec::new();
        encode_intra_region_frame_into(&moved_hdr, &moved_payload, Some(&key), &mut moved_wire)
            .unwrap();
        match router.handle_worker_frame(&moved_wire, now + Duration::from_millis(1)) {
            WorkerControlAction::MovedApplied {
                released_actions, ..
            } => {
                assert!(
                    released_actions.is_empty(),
                    "held remote edge ingress released by Moved must be dropped"
                );
            }
            other => panic!("expected MovedApplied, got {other:?}"),
        }
        assert_eq!(router.metrics().edge_ingress_remote_region_drops, 2);
        assert_eq!(router.metrics().hairpin_return_sent, 0);
        assert_eq!(router.metrics().edge_ingress_routed, 0);
        assert_eq!(router.metrics().held_packets_delivered, 0);
    }
}
