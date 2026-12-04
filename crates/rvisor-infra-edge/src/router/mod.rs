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

mod control;
mod engine;
mod relay;
mod udp_node;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;

use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};

use crate::blackout::{DEFAULT_DATA_PREFIX_48, JobIdRegionPartition};
use crate::control_stream::DEFAULT_CONTROL_PREFIX_48;

pub(crate) use control::verify_worker_frame;
pub use engine::EdgeRouter;
pub use relay::{MAX_RETIRED_SENDERS_PER_REGION, MAX_RX_SENDERS_PER_REGION};
pub use udp_node::{EdgeUdpNode, configure_udp_socket_buffers, enable_udp_gro};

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
#[derive(Clone)]
pub struct RemoteRegionPeer {
    pub region_id: u16,
    pub peer_edge_addr: SocketAddr,
    pub key_id: u16,
    /// 32-byte ChaCha20-Poly1305 key used when sending from this region to `region_id`.
    pub tx_key: [u8; 32],
    /// 32-byte ChaCha20-Poly1305 key used when receiving from `region_id`.
    pub rx_key: [u8; 32],
}

impl fmt::Debug for RemoteRegionPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteRegionPeer")
            .field("region_id", &self.region_id)
            .field("peer_edge_addr", &self.peer_edge_addr)
            .field("key_id", &self.key_id)
            .field("tx_key", &"<redacted>")
            .field("rx_key", &"<redacted>")
            .finish()
    }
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

/// Default maximum number of entries retained in each per-router lookup/epoch cache.
pub const DEFAULT_MAX_CACHE_ENTRIES: usize = 65_536;

/// Default `/48` ULA prefix for regional edge ingress addresses (`fd00:7276:0003::/48`).
pub const DEFAULT_EDGE_INGRESS_PREFIX_48: [u8; 6] = [0xfd, 0x00, 0x72, 0x76, 0x00, 0x03];

/// Configuration knobs for [`EdgeRouter`].
#[derive(Clone)]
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
    /// Maximum number of entries retained in each per-router cache
    /// (`dedicated_cache`, `port_block_cache`, `location_cache`, and `highest_seen_epoch`).
    pub max_cache_entries: usize,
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

impl fmt::Debug for EdgeRouterConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EdgeRouterConfig")
            .field("local_region_id", &self.local_region_id)
            .field("shared_egress_ips", &self.shared_egress_ips)
            .field("local_dedicated_ips", &self.local_dedicated_ips)
            .field("remote_public_ip_regions", &self.remote_public_ip_regions)
            .field("port_block_start", &self.port_block_start)
            .field("port_block_size", &self.port_block_size)
            .field("cache_ttl", &self.cache_ttl)
            .field("max_cache_entries", &self.max_cache_entries)
            .field("max_held_per_key", &self.max_held_per_key)
            .field("max_total_held", &self.max_total_held)
            .field("hold_ttl", &self.hold_ttl)
            .field("data_prefix_48", &self.data_prefix_48)
            .field("control_prefix_48", &self.control_prefix_48)
            .field("edge_ingress_prefix_48", &self.edge_ingress_prefix_48)
            .field("edge_ingress_addr", &self.edge_ingress_addr)
            .field("job_id_region_partition", &self.job_id_region_partition)
            .field(
                "intra_region_key",
                &self.intra_region_key.as_ref().map(|_| "<redacted>"),
            )
            .field("udp_recv_buf_bytes", &self.udp_recv_buf_bytes)
            .field("udp_send_buf_bytes", &self.udp_send_buf_bytes)
            .field("tunnel_rx_batch", &self.tunnel_rx_batch)
            .field("tunnel_rx_threads", &self.tunnel_rx_threads)
            .field("tunnel_rx_gro", &self.tunnel_rx_gro)
            .field("internet_tx_gso", &self.internet_tx_gso)
            .finish()
    }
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
            max_cache_entries: DEFAULT_MAX_CACHE_ENTRIES,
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
    /// Set the maximum number of entries retained in each per-router cache
    /// (`dedicated_cache`, `port_block_cache`, `location_cache`, and `highest_seen_epoch`).
    pub fn with_max_cache_entries(mut self, max_cache_entries: usize) -> Self {
        self.max_cache_entries = max_cache_entries.max(1);
        self
    }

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
