#![forbid(unsafe_code)]

//! M11 Cross-Region Live Evacuation & Replicated IPv4 Address-Pool Draining E2E Suite.
//!
//! Exercises the complete cross-region live evacuation stack across `rvisor-kernel-net`,
//! `rvisor-worker-switch`, `rvisor-infra-edge`, and `rvisor-infra-log`:
//! 1. Seamless continuation of an open bidirectional TCP stream across a Region 1 -> Region 2
//!    evacuation over the ChaCha20-Poly1305 L10 encrypted inter-region relay, direct Region 2
//!    egress for new flows (zero hairpin), and full 3-node Raft IPv4 pool drain -> quarantine ->
//!    retirement.
//! 2. Mid-evacuation Edge restart preserving Trap 11 per-sender-instance nonce safety (no nonce
//!    reuse or false replay drops) while keeping the live evacuated TCP stream alive.
//! 3. 3-node Raft replication, healthy-IP preference during drain, premature-retire rejection,
//!    duplicate `RequestId` idempotency, and `PortBlockStateMachine::snapshot()`/`restore()`
//!    fidelity for `draining_ips`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::port_blocks::{
    AllocatorCommand, AllocatorError, AllocatorEvent, IpDrainStatus, PoolConfig, PoolId,
    PortBlockStateMachine, ReplicatedAllocatorError, ReplicatedPortBlockGroup,
};
use rvisor_infra_edge::router::{
    DEFAULT_UDP_SOCKET_BUF_BYTES as EDGE_DEFAULT_UDP_SOCKET_BUF_BYTES, EdgeRouter,
    EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory, LookupResult, RemoteRegionPeer,
    SandboxLocation, configure_udp_socket_buffers as configure_edge_udp_socket_buffers,
};
use rvisor_infra_log::raft::{BoundRaftNode, ClusterConfig, NodeId, RaftConfig, WalDurability};
use rvisor_kernel_net::abi::{AF_INET, SandboxEpoch};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_LOCAL_IPV4, DEFAULT_PRIVATE_PREFIX, JobId as NetJobId,
    SandboxId, SandboxNetworkIdentity,
};
use rvisor_kernel_net::nat::EgressPortBlock;
use rvisor_kernel_net::stack::{NetStack, SnapshotMode};
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{
    CapturedFrame, NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS,
    NIC_FLAG_GSO, NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NicFrameMeta as NetNicMeta, VecTxSink,
};
use rvisor_protocol::{JobId, PlacementEpoch, RequestId};
use rvisor_ring::NicFrameMeta as RingNicMeta;
use rvisor_worker_switch::{
    AliasDirectory, EgressBlock as SwitchEgressBlock, EgressPolicy, ImportedSandboxState,
    InMemoryAliasDirectory, InMemoryLocationDirectory, IpCidr, LocationEntry, LocationLookup,
    ManualClock, MeshSet, MonotonicClock, NicFrame, NicFrameFlags, NicPort, RateLimits,
    SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig, UdpTunnelTransport,
    UpstreamResolver, WardenShmNicHandle,
};

const LINUX_EAGAIN: i32 = 11;

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);
static REQ_ID_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_req_id() -> RequestId {
    let n = REQ_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut id = [0u8; 16];
    id[0..8].copy_from_slice(&n.to_le_bytes());
    id[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    id
}

#[inline]
const fn to_net_job_id(id: JobId) -> NetJobId {
    NetJobId::new(id.shard, id.sequence)
}

#[inline]
fn net_meta_to_ring_meta(m: NetNicMeta) -> RingNicMeta {
    debug_assert_eq!(NIC_FLAG_TX_CSUM, rvisor_ring::NIC_FLAG_TX_CSUM);
    debug_assert_eq!(NIC_FLAG_RX_CSUM, rvisor_ring::NIC_FLAG_RX_CSUM);
    debug_assert_eq!(NIC_FLAG_GSO, rvisor_ring::NIC_FLAG_GSO);
    debug_assert_eq!(
        NIC_FLAG_DEDICATED_INGRESS,
        rvisor_ring::NIC_FLAG_DEDICATED_INGRESS
    );
    debug_assert_eq!(NIC_FLAG_EGRESS, rvisor_ring::NIC_FLAG_EGRESS);
    debug_assert_eq!(
        NIC_FLAG_CONTROL_ENDPOINT,
        rvisor_ring::NIC_FLAG_CONTROL_ENDPOINT
    );
    RingNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

#[inline]
fn switch_frame_to_net_meta(frame: &NicFrame) -> NetNicMeta {
    let mut flags = 0u16;
    if frame.header.flags.contains(NicFrameFlags::CSUM_RX_VERIFIED) {
        flags |= NIC_FLAG_RX_CSUM;
    }
    if frame
        .header
        .flags
        .contains(NicFrameFlags::DEDICATED_INGRESS)
    {
        flags |= NIC_FLAG_DEDICATED_INGRESS;
    }
    if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
        flags |= NIC_FLAG_CONTROL_ENDPOINT;
    }
    NetNicMeta::new(flags, 0, frame.payload.len() as u32)
}

// ============================================================================
// RAII Isolated Temp Directory & 3-Node Raft PortBlockCluster
// ============================================================================

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-m11-{label}-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create isolated temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct PortBlockCluster {
    nodes: HashMap<NodeId, Arc<ReplicatedPortBlockGroup>>,
    _temp_dir: TempDirGuard,
}

impl PortBlockCluster {
    fn start_3node(label: &str, pool_cfg: PoolConfig) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<PortBlockStateMachine>> = Vec::with_capacity(3);
        let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = ReplicatedPortBlockGroup::bind_ephemeral().expect("bind raft ephemeral");
            addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(addrs);
        let mut nodes = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = Some(temp_dir.path().join(format!("node-{id}")));
            let raft_cfg =
                RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, state_dir);
            let group = ReplicatedPortBlockGroup::spawn(pool_cfg, raft_cfg, Some(b))
                .expect("spawn ReplicatedPortBlockGroup replica");
            nodes.insert(id, Arc::new(group));
        }
        let cluster = Self {
            nodes,
            _temp_dir: temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(10))
            .expect("initial 3-node Raft leader elected");
        cluster
    }

    fn start_single(label: &str, pool_cfg: PoolConfig) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let id: NodeId = 1;
        let bound = ReplicatedPortBlockGroup::bind_ephemeral().expect("bind raft ephemeral");
        let cluster_cfg = ClusterConfig::voters_only(vec![(id, bound.addr)]);
        let raft_cfg = RaftConfig::new(
            id,
            cluster_cfg,
            WalDurability::InMemory,
            Some(temp_dir.path().join("node-1")),
        );
        let group = ReplicatedPortBlockGroup::spawn(pool_cfg, raft_cfg, Some(bound))
            .expect("spawn single-node ReplicatedPortBlockGroup");
        let mut nodes = HashMap::new();
        nodes.insert(id, Arc::new(group));
        let cluster = Self {
            nodes,
            _temp_dir: temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(10))
            .expect("single-node Raft leader elected");
        cluster
    }

    fn wait_for_leader(&self, timeout: Duration) -> Option<Arc<ReplicatedPortBlockGroup>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let candidate = self
                .nodes
                .values()
                .filter(|n| n.is_leader())
                .max_by_key(|n| n.leader_term())
                .cloned();
            if let Some(l) = candidate {
                return Some(l);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    fn leader(&self) -> Arc<ReplicatedPortBlockGroup> {
        self.wait_for_leader(Duration::from_secs(5))
            .expect("Raft leader available")
    }

    fn wait_all_applied(&self, min_index: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.nodes.values().all(|n| n.applied_index() >= min_index) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for all Raft replicas to apply index {min_index}");
    }
}

impl Drop for PortBlockCluster {
    fn drop(&mut self) {
        for node in self.nodes.values() {
            node.shutdown();
        }
    }
}

// ============================================================================
// WardenNetNode & Multi-Region InternetPeerNode
// ============================================================================

struct WardenNetNode {
    stack: NetStack,
    warden_nic: WardenShmNicHandle,
    pending_tx: VecDeque<CapturedFrame>,
    now_us: u64,
}

impl WardenNetNode {
    fn new(stack: NetStack, warden_nic: WardenShmNicHandle, start_us: u64) -> Self {
        Self {
            stack,
            warden_nic,
            pending_tx: VecDeque::new(),
            now_us: start_us,
        }
    }

    fn pump_tx(&mut self) -> usize {
        let mut sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut sink, self.now_us);
        for frame in sink.frames {
            self.pending_tx.push_back(frame);
        }

        let mut sent = 0usize;
        while let Some(frame) = self.pending_tx.pop_front() {
            let meta = net_meta_to_ring_meta(frame.meta);
            match self.warden_nic.tx_send_meta(meta, &frame.bytes) {
                Ok(_) => sent += 1,
                Err(e) if e.is_would_block() => {
                    self.pending_tx.push_front(frame);
                    break;
                }
                Err(e) => panic!("warden_nic.tx_send_meta failed: {e}"),
            }
        }
        sent
    }

    fn pump_rx(&mut self, max_frames: usize) -> usize {
        let mut raw_batch = Vec::with_capacity(max_frames.min(64));
        for _ in 0..max_frames {
            match self.warden_nic.try_recv() {
                Ok(frame) => raw_batch.push(frame),
                Err(e) if e.is_would_block() => break,
                Err(e) => panic!("warden_nic.try_recv failed: {e}"),
            }
        }
        if raw_batch.is_empty() {
            return 0;
        }
        let count = raw_batch.len();
        let mut data_frames = Vec::with_capacity(count);
        for frame in raw_batch {
            if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
                continue;
            }
            let meta = switch_frame_to_net_meta(&frame);
            data_frames.push((meta, frame.payload));
        }
        if !data_frames.is_empty() {
            let refs: Vec<(NetNicMeta, &[u8])> = data_frames
                .iter()
                .map(|(m, b)| (*m, b.as_slice()))
                .collect();
            let _ = self.stack.process_rx_batch(&refs, self.now_us);
        }
        self.stack
            .set_rx_consumer_idx(self.warden_nic.rx_consumer_idx());
        count
    }

    fn advance_and_poll_timers(&mut self, delta_us: u64) {
        self.now_us += delta_us;
        let _ = self.stack.poll_timers(self.now_us);
    }

    fn rx_consumer_idx(&self) -> u64 {
        self.warden_nic.rx_consumer_idx()
    }
}

/// Simulated internet TCP server that routes outbound IPv4 packets by destination IP
/// across regional Edge internet sockets (simulating regional BGP prefixes).
struct MultiRegionInternetPeer {
    stack: NetStack,
    udp_sock: UdpSocket,
    routes: HashMap<Ipv4Addr, SocketAddr>,
    now_us: u64,
}

impl MultiRegionInternetPeer {
    fn new(peer_ipv4: Ipv4Addr, udp_sock: UdpSocket, cfg: TcpConfig) -> Self {
        udp_sock
            .set_nonblocking(true)
            .expect("internet peer udp nonblocking");
        let _ = configure_edge_udp_socket_buffers(
            &udp_sock,
            EDGE_DEFAULT_UDP_SOCKET_BUF_BYTES,
            EDGE_DEFAULT_UDP_SOCKET_BUF_BYTES,
        );
        let ident = SandboxNetworkIdentity::new(
            SandboxId::new(99, 1),
            DEFAULT_PRIVATE_PREFIX,
            DEFAULT_CONTROL_PREFIX,
            peer_ipv4,
            SandboxEpoch::INITIAL,
        );
        let stack = NetStack::new(ident, 4, cfg);
        Self {
            stack,
            udp_sock,
            routes: HashMap::new(),
            now_us: 1_000_000,
        }
    }

    fn set_route(&mut self, public_ip: Ipv4Addr, edge_internet_addr: SocketAddr) {
        self.routes.insert(public_ip, edge_internet_addr);
    }

    fn pump(&mut self) -> usize {
        let mut work = 0usize;
        let mut rx_bufs = Vec::new();
        let mut tmp = [0u8; 65_536];
        for _ in 0..256 {
            match self.udp_sock.recv_from(&mut tmp) {
                Ok((n, _)) => rx_bufs.push(tmp[..n].to_vec()),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("internet peer recv_from failed: {e}"),
            }
        }
        if !rx_bufs.is_empty() {
            work += rx_bufs.len();
            let refs: Vec<(NetNicMeta, &[u8])> = rx_bufs
                .iter()
                .map(|b| (NetNicMeta::new(0, 0, b.len() as u32), b.as_slice()))
                .collect();
            let _ = self.stack.process_rx_batch(&refs, self.now_us);
        }

        let mut tx_sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut tx_sink, self.now_us);
        for frame in tx_sink.frames {
            assert!(
                frame.bytes.len() >= 20 && (frame.bytes[0] >> 4) == 4,
                "expected IPv4 packet from internet peer"
            );
            let dst_ip = Ipv4Addr::new(
                frame.bytes[16],
                frame.bytes[17],
                frame.bytes[18],
                frame.bytes[19],
            );
            let target_edge = *self
                .routes
                .get(&dst_ip)
                .unwrap_or_else(|| panic!("no internet route for {dst_ip}"));
            self.udp_sock
                .send_to(&frame.bytes, target_edge)
                .expect("internet peer send_to edge");
            work += 1;
        }
        work
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_switch(
    worker_id: u64,
    region_id: u16,
    edge_tunnel_addr: SocketAddr,
    locations: Arc<InMemoryLocationDirectory>,
    aliases: Arc<InMemoryAliasDirectory>,
    upstream: Arc<rvisor_worker_switch::MockUpstreamResolver>,
    clock: Arc<ManualClock>,
    intra_region_key: [u8; 32],
) -> Switch {
    let mut cfg = SwitchConfig::new(worker_id, region_id, [0x5Au8; 32], [0xC3u8; 32]);
    cfg.tunnel_crypto.intra_region_key = Some(intra_region_key);
    cfg.edge_addrs.insert(region_id, edge_tunnel_addr);
    cfg.default_edge_addr = Some(edge_tunnel_addr);
    cfg.authenticated_edges.insert(edge_tunnel_addr);
    let transport = Arc::new(
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind switch udp"),
    );
    Switch::new(
        cfg,
        transport,
        locations as Arc<dyn LocationLookup>,
        aliases as Arc<dyn AliasDirectory>,
        upstream as Arc<dyn UpstreamResolver>,
        clock as Arc<dyn MonotonicClock>,
        None,
    )
    .expect("spawn switch")
}

fn pump_network_once(
    nodes: &mut [&mut WardenNetNode],
    switches: &[&Switch],
    peer: &mut MultiRegionInternetPeer,
) -> usize {
    let mut work = 0usize;
    for node in nodes.iter_mut() {
        work += node.pump_tx();
    }
    for sw in switches {
        work += sw.poll_once();
    }
    work += peer.pump();
    for sw in switches {
        work += sw.poll_once();
    }
    for node in nodes.iter_mut() {
        work += node.pump_rx(64);
        work += node.pump_tx();
    }
    for sw in switches {
        work += sw.poll_once();
    }
    work
}

fn pump_until(
    nodes: &mut [&mut WardenNetNode],
    switches: &[&Switch],
    peer: &mut MultiRegionInternetPeer,
    timeout: Duration,
    mut pred: impl FnMut(&[&mut WardenNetNode], &MultiRegionInternetPeer) -> bool,
) {
    let deadline = Instant::now() + timeout;
    let mut idle_iters = 0u32;
    while !pred(nodes, peer) {
        let work = pump_network_once(nodes, switches, peer);
        if pred(nodes, peer) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for M11 dataplane condition after {timeout:?}"
        );
        if work == 0 {
            idle_iters += 1;
            if idle_iters.is_multiple_of(5) {
                for node in nodes.iter_mut() {
                    node.advance_and_poll_timers(5_000);
                }
                peer.now_us += 5_000;
                let _ = peer.stack.poll_timers(peer.now_us);
            }
            thread::sleep(Duration::from_millis(1));
        } else {
            idle_iters = 0;
        }
    }
}

/// Pump until the hairpinned connection has nothing left in transit.
///
/// The edges relay on their own threads, so a transfer that has delivered its last byte can
/// still have acknowledgements and window updates on the way. Quiet means: no node had work,
/// no TCP timer is armed at either end, each edge has seen every frame the other relayed, and
/// no hairpin counter moved, for `QUIET_ROUNDS` consecutive rounds.
fn pump_until_hairpin_quiet(
    nodes: &mut [&mut WardenNetNode],
    switches: &[&Switch],
    peer: &mut MultiRegionInternetPeer,
    edges: [&EdgeUdpNode; 2],
) {
    const QUIET_ROUNDS: u32 = 100;
    let read = || {
        let (a, b) = (edges[0].metrics(), edges[1].metrics());
        (
            a.hairpin_return_sent,
            a.hairpin_outbound_emitted,
            b.hairpin_return_received,
            b.hairpin_outbound_sent,
        )
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last = read();
    let mut quiet = 0u32;
    while quiet < QUIET_ROUNDS {
        assert!(
            Instant::now() < deadline,
            "hairpin traffic did not settle: (e1 return_sent, e1 outbound_emitted, \
             e2 return_received, e2 outbound_sent) = {last:?}; edge1 {:?}; edge2 {:?}",
            edges[0].metrics(),
            edges[1].metrics()
        );
        for node in nodes.iter_mut() {
            node.advance_and_poll_timers(1_000);
        }
        peer.now_us += 1_000;
        let _ = peer.stack.poll_timers(peer.now_us);
        let work = pump_network_once(nodes, switches, peer);
        thread::sleep(Duration::from_millis(1));
        let now = read();
        let timers_idle = peer.stack.next_timer_deadline_us().is_none()
            && nodes
                .iter()
                .all(|n| n.stack.next_timer_deadline_us().is_none());
        if work == 0 && timers_idle && now == last && now.0 == now.2 && now.1 == now.3 {
            quiet += 1;
        } else {
            quiet = 0;
            last = now;
        }
    }
}

fn tcp_drain_nonblocking(
    stack: &NetStack,
    sock: TcpSocketId,
    now_us: u64,
    out: &mut Vec<u8>,
) -> bool {
    let mut buf = [0u8; 32_768];
    loop {
        match stack.tcp_recv(sock, &mut buf, false, now_us) {
            Ok((0, _)) => return true,
            Ok((n, _)) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.0 == LINUX_EAGAIN => return false,
            Err(e) => panic!("unexpected tcp_recv error: {e:?}"),
        }
    }
}

fn tcp_send_all_from_guest(
    node: &mut WardenNetNode,
    sock: TcpSocketId,
    data: &[u8],
    switches: &[&Switch],
    peer: &mut MultiRegionInternetPeer,
    peer_sock: TcpSocketId,
    peer_rx_out: &mut Vec<u8>,
) {
    let mut off = 0usize;
    let deadline = Instant::now() + Duration::from_secs(15);
    while off < data.len() || peer_rx_out.len() < data.len() {
        if off < data.len() {
            match node.stack.tcp_send(sock, &data[off..], node.now_us) {
                Ok((n, _)) if n > 0 => off += n,
                Ok(_) => {}
                Err(e) if e.0 == LINUX_EAGAIN => {}
                Err(e) => panic!("guest tcp_send failed: {e:?}"),
            }
        }
        let work = pump_network_once(&mut [node], switches, peer);
        tcp_drain_nonblocking(&peer.stack, peer_sock, peer.now_us, peer_rx_out);
        if work == 0 {
            node.advance_and_poll_timers(2_000);
            peer.now_us += 2_000;
            let _ = peer.stack.poll_timers(peer.now_us);
            thread::sleep(Duration::from_micros(250));
        }
        assert!(
            Instant::now() < deadline,
            "timed out sending guest->peer TCP payload (sent {off}/{}, received {})",
            data.len(),
            peer_rx_out.len()
        );
    }
}

fn tcp_send_all_from_peer(
    node: &mut WardenNetNode,
    guest_sock: TcpSocketId,
    data: &[u8],
    switches: &[&Switch],
    peer: &mut MultiRegionInternetPeer,
    peer_sock: TcpSocketId,
    guest_rx_out: &mut Vec<u8>,
) {
    let mut off = 0usize;
    let deadline = Instant::now() + Duration::from_secs(15);
    while off < data.len() || guest_rx_out.len() < data.len() {
        if off < data.len() {
            match peer.stack.tcp_send(peer_sock, &data[off..], peer.now_us) {
                Ok((n, _)) if n > 0 => off += n,
                Ok(_) => {}
                Err(e) if e.0 == LINUX_EAGAIN => {}
                Err(e) => panic!("peer tcp_send failed: {e:?}"),
            }
        }
        let work = pump_network_once(&mut [node], switches, peer);
        tcp_drain_nonblocking(&node.stack, guest_sock, node.now_us, guest_rx_out);
        if work == 0 {
            node.advance_and_poll_timers(2_000);
            peer.now_us += 2_000;
            let _ = peer.stack.poll_timers(peer.now_us);
            thread::sleep(Duration::from_micros(250));
        }
        assert!(
            Instant::now() < deadline,
            "timed out sending peer->guest TCP payload (sent {off}/{}, received {})",
            data.len(),
            guest_rx_out.len()
        );
    }
}

fn spawn_regional_edge(
    region_id: u16,
    shared_ip: Ipv4Addr,
    intra_region_key: [u8; 32],
    port_blocks: rvisor_infra_edge::port_blocks::ReplicatedPortBlockLookup,
    dir: Arc<InMemoryDirectory>,
    internet_peer_addr: SocketAddr,
) -> EdgeUdpNode {
    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let cfg = EdgeRouterConfig {
        local_region_id: region_id,
        shared_egress_ips: shared_ips,
        intra_region_key: Some(intra_region_key),
        ..EdgeRouterConfig::default()
    };
    let router = EdgeRouter::new(cfg, dir.clone(), Arc::new(port_blocks), dir);
    EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(internet_peer_addr),
    )
    .expect("spawn regional EdgeUdpNode")
}

// ============================================================================
// Test 1: Full Cross-Region Live Evacuation + Origin IPv4 Pool Draining E2E
// ============================================================================

#[test]
fn m11_cross_region_evacuation_continues_open_tcp_and_drains_origin_ip_pool() {
    let region1_id = 1u16;
    let region2_id = 2u16;
    let region1_ip = Ipv4Addr::new(198, 51, 100, 10);
    let region2_ip = Ipv4Addr::new(203, 0, 113, 20);
    let server_ip = Ipv4Addr::new(192, 0, 2, 50);
    let server_port = 8443u16;

    let tenant_id = 7u64;
    let network_id = 101u64;
    let job_a = JobId::new(1, 1001);
    let job_b = JobId::new(1, 1002);

    let quarantine_ms = 5_000u64;
    let pool_cfg = PoolConfig {
        port_start: 1024,
        port_end: 1024 + 64 * 4,
        block_size: 64,
        quarantine_ms,
    };

    // 1. Start Region 1 (3-node Raft) and Region 2 (replicated group) port-block allocators.
    let r1_cluster = PortBlockCluster::start_3node("r1-evac", pool_cfg);
    let r2_cluster = PortBlockCluster::start_single("r2-evac", pool_cfg);

    let r1_leader = r1_cluster.leader();
    r1_leader
        .register_address(next_req_id(), PoolId::Shared, region1_ip, region1_id)
        .expect("register region1 IP");
    let r1_block = r1_leader
        .assign_placement(next_req_id(), job_a, PoolId::Shared, 1_000)
        .expect("assign region1 egress block to job_a");
    assert_eq!(r1_block.public_ip, region1_ip);
    assert_eq!(r1_block.region_id, region1_id);
    r1_cluster.wait_all_applied(r1_leader.commit_index(), Duration::from_secs(5));

    let r2_leader = r2_cluster.leader();
    r2_leader
        .register_address(next_req_id(), PoolId::Shared, region2_ip, region2_id)
        .expect("register region2 IP");
    r2_cluster.wait_all_applied(r2_leader.commit_index(), Duration::from_secs(5));

    // 2. Bind simulated internet TCP server UDP socket and regional Edge nodes.
    let internet_sock = UdpSocket::bind("127.0.0.1:0").expect("bind internet peer udp");
    let internet_addr = internet_sock.local_addr().unwrap();

    let r1_intra_key = [0xA1u8; 32];
    let r2_intra_key = [0xB2u8; 32];
    let key_1_to_2 = [0x12u8; 32];
    let key_2_to_1 = [0x21u8; 32];

    let r1_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let r2_dir = Arc::new(InMemoryDirectory::new(1024, 64));

    let edge1 = spawn_regional_edge(
        region1_id,
        region1_ip,
        r1_intra_key,
        r1_leader.lookup(),
        Arc::clone(&r1_dir),
        internet_addr,
    );
    let edge2 = spawn_regional_edge(
        region2_id,
        region2_ip,
        r2_intra_key,
        r2_leader.lookup(),
        Arc::clone(&r2_dir),
        internet_addr,
    );

    // Register bidirectional ChaCha20-Poly1305 L10 inter-region peer keys.
    edge1.add_remote_region_peer(RemoteRegionPeer {
        region_id: region2_id,
        peer_edge_addr: edge2.inter_region_addr(),
        key_id: 1,
        tx_key: key_1_to_2,
        rx_key: key_2_to_1,
    });
    edge2.add_remote_region_peer(RemoteRegionPeer {
        region_id: region1_id,
        peer_edge_addr: edge1.inter_region_addr(),
        key_id: 1,
        tx_key: key_2_to_1,
        rx_key: key_1_to_2,
    });
    edge2.register_remote_public_ip(IpAddr::V4(region1_ip), region1_id);

    // 3. Spawn Worker 1 (Region 1) and Worker 2 (Region 2) Switches.
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(rvisor_worker_switch::MockUpstreamResolver::new());
    let clock = Arc::new(ManualClock::new(10_000));

    let sw1 = spawn_switch(
        1,
        region1_id,
        edge1.tunnel_addr(),
        Arc::clone(&locations),
        Arc::clone(&aliases),
        Arc::clone(&upstream),
        Arc::clone(&clock),
        r1_intra_key,
    );
    let sw2 = spawn_switch(
        2,
        region2_id,
        edge2.tunnel_addr(),
        Arc::clone(&locations),
        Arc::clone(&aliases),
        Arc::clone(&upstream),
        Arc::clone(&clock),
        r2_intra_key,
    );

    // 4. Attach Sandbox A on Worker 1 (Region 1).
    let (port1, warden_nic1) = SharedMemNicPort::pair().expect("shm nic pair 1");
    let port1 = Arc::new(port1);
    let sw_r1_block = SwitchEgressBlock {
        public_ipv4: r1_block.public_ip,
        port_base: r1_block.port_start,
        port_len: r1_block.port_count,
        region_id: region1_id,
    };
    let egress_policy = EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(192, 0, 2, 0), 24)]);
    let ipv6_a: Ipv6Addr = sw1
        .register_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id,
            network_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![sw_r1_block],
            dedicated_ingress_ips: vec![],
            egress_policy: egress_policy.clone(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port1) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .expect("register job_a on sw1");

    let loc_r1 = SandboxLocation {
        job_id: job_a,
        worker_id: 1,
        worker_addr: sw1.local_tunnel_addr(),
        epoch: PlacementEpoch(1),
        network_id,
        region_id: region1_id,
    };
    r1_dir.set_location(job_a, LookupResult::Found(loc_r1.clone()));
    r2_dir.set_location(job_a, LookupResult::Found(loc_r1));
    locations.upsert(LocationEntry {
        job_id: job_a,
        worker_id: 1,
        worker_addr: sw1.local_tunnel_addr(),
        region_id: region1_id,
        epoch: PlacementEpoch(1),
        tenant_id,
        environment_id: 0,
        network_id,
        mesh_ids: MeshSet::EMPTY,
    });

    let tcp_cfg = TcpConfig::default();
    let ident_a = SandboxNetworkIdentity::new_default(to_net_job_id(job_a));
    assert_eq!(ident_a.ipv6_addr, ipv6_a);
    let stack_a = NetStack::new(ident_a, 4, tcp_cfg);
    stack_a.add_egress_block(EgressPortBlock::new(
        region1_id,
        r1_block.public_ip,
        r1_block.port_start,
        r1_block.port_count,
    ));
    let mut node_a = WardenNetNode::new(stack_a, warden_nic1, 1_000_000);

    // 5. Start Internet TCP server listening on `server_ip:server_port`.
    let mut internet_peer = MultiRegionInternetPeer::new(server_ip, internet_sock, tcp_cfg);
    internet_peer.set_route(region1_ip, edge1.internet_addr());
    internet_peer.set_route(region2_ip, edge2.internet_addr());

    let listen_sock = internet_peer
        .stack
        .tcp_socket(AF_INET)
        .expect("create server listen socket");
    internet_peer
        .stack
        .tcp_bind(
            listen_sock,
            NetSocketAddr::new(IpAddrBytes::from_v4(server_ip), server_port),
        )
        .expect("bind server socket");
    internet_peer
        .stack
        .tcp_listen(listen_sock, 16)
        .expect("listen server socket");

    // 6. Guest on Worker 1 opens TCP connection to internet server and exchanges "before-evacuation".
    let guest_conn1 = node_a
        .stack
        .tcp_socket(AF_INET)
        .expect("create guest tcp socket 1");
    let _ = node_a.stack.tcp_connect(
        guest_conn1,
        NetSocketAddr::new(IpAddrBytes::from_v4(server_ip), server_port),
        node_a.now_us,
    );

    let mut server_conn1: Option<(TcpSocketId, NetSocketAddr)> = None;
    pump_until(
        &mut [&mut node_a],
        &[&sw1, &sw2],
        &mut internet_peer,
        Duration::from_secs(5),
        |nodes, peer| {
            if server_conn1.is_none()
                && let Ok(accepted) = peer.stack.tcp_accept(listen_sock)
            {
                server_conn1 = Some(accepted);
            }
            server_conn1.is_some()
                && nodes[0].stack.tcp_state(guest_conn1) == Some(TcpState::Established)
        },
    );
    let (server_conn1_id, server_conn1_peer_addr) = server_conn1.unwrap();
    assert_eq!(
        server_conn1_peer_addr.ip,
        IpAddrBytes::from_v4(region1_ip),
        "initial TCP connection must egress with Region 1 public IP"
    );

    let mut rx_before_server = Vec::new();
    tcp_send_all_from_guest(
        &mut node_a,
        guest_conn1,
        b"before-evacuation",
        &[&sw1, &sw2],
        &mut internet_peer,
        server_conn1_id,
        &mut rx_before_server,
    );
    assert_eq!(rx_before_server, b"before-evacuation");

    let mut rx_before_guest = Vec::new();
    tcp_send_all_from_peer(
        &mut node_a,
        guest_conn1,
        b"ack-before-evacuation",
        &[&sw1, &sw2],
        &mut internet_peer,
        server_conn1_id,
        &mut rx_before_guest,
    );
    assert_eq!(rx_before_guest, b"ack-before-evacuation");

    // 7. Begin draining Region 1's IPv4 address on the 3-node Raft cluster!
    let drain_status = r1_leader
        .begin_ip_drain(next_req_id(), PoolId::Shared, region1_ip, 2_000)
        .expect("begin_ip_drain on Region 1");
    assert_eq!(
        drain_status,
        IpDrainStatus {
            public_ip: region1_ip,
            registered: true,
            draining: true,
            active_blocks: 1,
            quarantined_blocks: 0,
        }
    );
    assert!(!drain_status.is_fully_drained());
    r1_cluster.wait_all_applied(r1_leader.commit_index(), Duration::from_secs(5));

    // Verify a second sandbox cannot allocate from the draining Region 1 IP.
    let alloc_err = r1_leader
        .assign_placement(next_req_id(), job_b, PoolId::Shared, 2_100)
        .expect_err("draining IP must refuse new allocations");
    assert_eq!(
        alloc_err,
        ReplicatedAllocatorError::Allocator(AllocatorError::PoolExhausted(PoolId::Shared))
    );

    // Verify premature retirement fails with IpNotDrained { active_blocks: 1, quarantined_blocks: 0 }.
    let retire_err = r1_leader
        .retire_drained_ip(next_req_id(), PoolId::Shared, region1_ip, 2_200)
        .expect_err("retire_drained_ip must fail while active_blocks == 1");
    assert_eq!(
        retire_err,
        ReplicatedAllocatorError::Allocator(AllocatorError::IpNotDrained {
            public_ip: region1_ip,
            active_blocks: 1,
            quarantined_blocks: 0,
        })
    );

    // Verify existing block on draining IP remains routable!
    assert_eq!(
        r1_leader.lookup_owner(region1_ip, r1_block.port_start),
        LookupResult::Found(job_a)
    );

    // 8. Live-evacuate Sandbox A from Worker 1 (Region 1) -> Worker 2 (Region 2)!
    let r2_block = r2_leader
        .assign_placement(next_req_id(), job_a, PoolId::Shared, 2_500)
        .expect("assign fresh Region 2 egress block");
    assert_eq!(r2_block.public_ip, region2_ip);
    assert_eq!(r2_block.region_id, region2_id);
    r2_cluster.wait_all_applied(r2_leader.commit_index(), Duration::from_secs(5));

    let frozen_consumer_idx = node_a.rx_consumer_idx();
    let stack_snap = node_a.stack.snapshot_transient();
    assert_eq!(stack_snap.mode, SnapshotMode::Transient);

    sw2.prepare_move_in(
        job_a,
        PlacementEpoch(2),
        network_id,
        0,
        MeshSet::EMPTY,
        Some(sw1.local_tunnel_addr()),
    )
    .expect("prepare_move_in on sw2");
    let move_out = sw1
        .begin_move_out(
            job_a,
            frozen_consumer_idx,
            2,
            sw2.local_tunnel_addr(),
            region2_id,
            PlacementEpoch(2),
        )
        .expect("begin_move_out on sw1");

    // Restore NetStack on Worker 2 and activate Region 2's fresh block as primary while keeping
    // Region 1's draining block active for the existing TCP connection!
    let restored_stack = NetStack::restore_snapshot(&stack_snap, node_a.stack.config())
        .expect("restore NetStack transient snapshot");
    restored_stack.activate_new_region_egress_block(EgressPortBlock::new(
        region2_id,
        r2_block.public_ip,
        r2_block.port_start,
        r2_block.port_count,
    ));
    drop(node_a);

    let (port2, warden_nic2) = SharedMemNicPort::pair().expect("shm nic pair 2");
    let port2 = Arc::new(port2);
    let sw_r1_block_on_sw2 = SwitchEgressBlock {
        public_ipv4: r1_block.public_ip,
        port_base: r1_block.port_start,
        port_len: r1_block.port_count,
        // Route intra-region to local Edge 2; Edge 2's `remote_public_ip_regions`
        // relays `region1_ip` over the L10 ChaCha20-Poly1305 tunnel to Edge 1.
        region_id: region2_id,
    };
    let sw_r2_block = SwitchEgressBlock {
        public_ipv4: r2_block.public_ip,
        port_base: r2_block.port_start,
        port_len: r2_block.port_count,
        region_id: region2_id,
    };
    sw2.attach_moved_sandbox(SandboxRegistration {
        job_id: job_a,
        tenant_id,
        network_id,
        epoch: PlacementEpoch(2),
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![sw_r1_block_on_sw2, sw_r2_block],
        dedicated_ingress_ips: vec![],
        egress_policy,
        rate_limits: RateLimits::UNLIMITED,
        nic: Arc::clone(&port2) as Arc<dyn NicPort>,
        imported_state: Some(ImportedSandboxState::SealedToken(
            move_out.sealed_state_token,
        )),
    })
    .expect("attach_moved_sandbox on sw2");

    // Update location directories in both regions to (region=2, worker=2, epoch=2).
    let loc_r2 = SandboxLocation {
        job_id: job_a,
        worker_id: 2,
        worker_addr: sw2.local_tunnel_addr(),
        epoch: PlacementEpoch(2),
        network_id,
        region_id: region2_id,
    };
    r1_dir.set_location(job_a, LookupResult::Found(loc_r2.clone()));
    r2_dir.set_location(job_a, LookupResult::Found(loc_r2));
    locations.upsert(LocationEntry {
        job_id: job_a,
        worker_id: 2,
        worker_addr: sw2.local_tunnel_addr(),
        region_id: region2_id,
        epoch: PlacementEpoch(2),
        tenant_id,
        environment_id: 0,
        network_id,
        mesh_ids: MeshSet::EMPTY,
    });
    // Evict stale worker 1 location cache on Edge 1 so it immediately queries updated Region 2 location.
    edge1.on_worker_departed(1);

    let mut node_a_r2 = WardenNetNode::new(restored_stack, warden_nic2, 2_000_000);

    // 9. Continue the EXACT SAME open TCP connection across the ChaCha20-Poly1305 L10 relay:
    //    exchange "after-evacuation" + 256 KiB bidirectional bulk transfer!
    let mut rx_after_server = Vec::new();
    tcp_send_all_from_guest(
        &mut node_a_r2,
        guest_conn1,
        b"after-evacuation",
        &[&sw2],
        &mut internet_peer,
        server_conn1_id,
        &mut rx_after_server,
    );
    assert_eq!(rx_after_server, b"after-evacuation");

    let bulk_len = 256 * 1024;
    let bulk_guest_to_server: Vec<u8> =
        (0..bulk_len).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
    let bulk_server_to_guest: Vec<u8> = (0..bulk_len)
        .map(|i| ((i * 17 + 131) & 0xff) as u8)
        .collect();

    let mut rx_bulk_server = Vec::with_capacity(bulk_len);
    tcp_send_all_from_guest(
        &mut node_a_r2,
        guest_conn1,
        &bulk_guest_to_server,
        &[&sw2],
        &mut internet_peer,
        server_conn1_id,
        &mut rx_bulk_server,
    );
    assert_eq!(
        rx_bulk_server, bulk_guest_to_server,
        "256 KiB guest->server bulk transfer across L10 relay must be 100% intact"
    );

    let mut rx_bulk_guest = Vec::with_capacity(bulk_len);
    tcp_send_all_from_peer(
        &mut node_a_r2,
        guest_conn1,
        &bulk_server_to_guest,
        &[&sw2],
        &mut internet_peer,
        server_conn1_id,
        &mut rx_bulk_guest,
    );
    assert_eq!(
        rx_bulk_guest, bulk_server_to_guest,
        "256 KiB server->guest bulk transfer across L10 relay must be 100% intact"
    );

    let e1_metrics = edge1.metrics();
    let e2_metrics = edge2.metrics();
    assert!(
        e1_metrics.hairpin_return_sent > 0 && e1_metrics.hairpin_outbound_emitted > 0,
        "Edge 1 must relay encrypted hairpin traffic in both directions: {e1_metrics:?}"
    );
    assert!(
        e2_metrics.hairpin_return_received > 0 && e2_metrics.hairpin_outbound_sent > 0,
        "Edge 2 must relay encrypted hairpin traffic in both directions: {e2_metrics:?}"
    );
    assert_eq!(e1_metrics.hairpin_auth_failures, 0);
    assert_eq!(e1_metrics.hairpin_replay_rejects, 0);
    assert_eq!(e2_metrics.hairpin_auth_failures, 0);
    assert_eq!(e2_metrics.hairpin_replay_rejects, 0);
    assert_eq!(
        node_a_r2.stack.tcp_state(guest_conn1),
        Some(TcpState::Established)
    );

    // 10. Open a BRAND-NEW TCP connection from the evacuated sandbox on Worker 2:
    //     verify it egresses directly through Region 2's `203.0.113.20` with ZERO hairpin!
    //     The open connection stays established; let its traffic land before reading counters.
    pump_until_hairpin_quiet(
        &mut [&mut node_a_r2],
        &[&sw2],
        &mut internet_peer,
        [&edge1, &edge2],
    );
    let e1_hairpin_before = (
        edge1.metrics().hairpin_return_sent,
        edge1.metrics().hairpin_outbound_emitted,
    );
    let e2_hairpin_before = (
        edge2.metrics().hairpin_return_received,
        edge2.metrics().hairpin_outbound_sent,
    );

    let guest_conn2 = node_a_r2
        .stack
        .tcp_socket(AF_INET)
        .expect("create guest tcp socket 2");
    let _ = node_a_r2.stack.tcp_connect(
        guest_conn2,
        NetSocketAddr::new(IpAddrBytes::from_v4(server_ip), server_port),
        node_a_r2.now_us,
    );

    let mut server_conn2: Option<(TcpSocketId, NetSocketAddr)> = None;
    pump_until(
        &mut [&mut node_a_r2],
        &[&sw2],
        &mut internet_peer,
        Duration::from_secs(5),
        |nodes, peer| {
            if server_conn2.is_none()
                && let Ok(accepted) = peer.stack.tcp_accept(listen_sock)
            {
                server_conn2 = Some(accepted);
            }
            server_conn2.is_some()
                && nodes[0].stack.tcp_state(guest_conn2) == Some(TcpState::Established)
        },
    );
    let (server_conn2_id, server_conn2_peer_addr) = server_conn2.unwrap();
    assert_eq!(
        server_conn2_peer_addr.ip,
        IpAddrBytes::from_v4(region2_ip),
        "new TCP connection after evacuation must egress directly via Region 2 IP"
    );

    let mut rx_direct = Vec::new();
    tcp_send_all_from_guest(
        &mut node_a_r2,
        guest_conn2,
        b"direct-region2-zero-hairpin",
        &[&sw2],
        &mut internet_peer,
        server_conn2_id,
        &mut rx_direct,
    );
    assert_eq!(rx_direct, b"direct-region2-zero-hairpin");

    assert_eq!(
        (
            edge1.metrics().hairpin_return_sent,
            edge1.metrics().hairpin_outbound_emitted,
        ),
        e1_hairpin_before,
        "direct Region 2 connection must produce zero Edge 1 hairpin traffic"
    );
    assert_eq!(
        (
            edge2.metrics().hairpin_return_received,
            edge2.metrics().hairpin_outbound_sent,
        ),
        e2_hairpin_before,
        "direct Region 2 connection must produce zero Edge 2 hairpin traffic"
    );

    // 11. Close origin TCP connection, release Region 1 block, verify quarantine blocks retirement,
    //     then advance time past quarantine and retire Region 1's IP across all 3 Raft nodes!
    let _ = node_a_r2.stack.tcp_close(guest_conn1, node_a_r2.now_us);
    let _ = internet_peer
        .stack
        .tcp_close(server_conn1_id, internet_peer.now_us);
    for _ in 0..20 {
        pump_network_once(&mut [&mut node_a_r2], &[&sw2], &mut internet_peer);
    }

    r1_leader
        .release_block(
            next_req_id(),
            r1_block.public_ip,
            r1_block.block_index,
            true,
            10_000,
        )
        .expect("release Region 1 port block into quarantine");
    r1_cluster.wait_all_applied(r1_leader.commit_index(), Duration::from_secs(5));

    // Still quarantined at t = 12_000 (< 10_000 + 5_000).
    let status_quar = r1_leader.ip_drain_status(PoolId::Shared, region1_ip, 12_000);
    assert_eq!(
        status_quar,
        IpDrainStatus {
            public_ip: region1_ip,
            registered: true,
            draining: true,
            active_blocks: 0,
            quarantined_blocks: 1,
        }
    );
    assert!(!status_quar.is_fully_drained());

    let retire_quar_err = r1_leader
        .retire_drained_ip(next_req_id(), PoolId::Shared, region1_ip, 12_000)
        .expect_err("retire_drained_ip must reject while block is quarantined");
    assert_eq!(
        retire_quar_err,
        ReplicatedAllocatorError::Allocator(AllocatorError::IpNotDrained {
            public_ip: region1_ip,
            active_blocks: 0,
            quarantined_blocks: 1,
        })
    );

    // Advance past quarantine (`10_000 + 5_000 = 15_000`).
    let status_ready = r1_leader.ip_drain_status(PoolId::Shared, region1_ip, 15_001);
    assert!(
        status_ready.is_fully_drained(),
        "IP must report is_fully_drained() once quarantine expires: {status_ready:?}"
    );

    r1_leader
        .retire_drained_ip(next_req_id(), PoolId::Shared, region1_ip, 15_001)
        .expect("retire_drained_ip succeeds after quarantine expires");
    let retire_idx = r1_leader.commit_index();
    r1_cluster.wait_all_applied(retire_idx, Duration::from_secs(5));

    // Verify retirement replicated cleanly to all 3 Raft nodes.
    for (&node_id, node) in &r1_cluster.nodes {
        let st = node.ip_drain_status(PoolId::Shared, region1_ip, 15_001);
        assert!(
            !st.registered && !st.draining && st.active_blocks == 0 && st.quarantined_blocks == 0,
            "Raft replica {node_id} must reflect retired IP: {st:?}"
        );
        assert_eq!(
            node.lookup_owner(region1_ip, r1_block.port_start),
            LookupResult::NotFound
        );
    }
}

// ============================================================================
// Test 2: Edge Restart Mid-Evacuation Preserves Trap 11 Nonces & Live TCP
// ============================================================================

#[test]
fn m11_inter_region_relay_edge_restart_preserves_monotonic_nonces_and_live_tcp() {
    let region1_id = 1u16;
    let region2_id = 2u16;
    let region1_ip = Ipv4Addr::new(198, 51, 100, 30);
    let region2_ip = Ipv4Addr::new(203, 0, 113, 40);
    let server_ip = Ipv4Addr::new(192, 0, 2, 60);
    let server_port = 9443u16;

    let tenant_id = 9u64;
    let network_id = 202u64;
    let job_a = JobId::new(2, 2001);

    let pool_cfg = PoolConfig {
        port_start: 2048,
        port_end: 2048 + 64 * 4,
        block_size: 64,
        quarantine_ms: 5_000,
    };

    let r1_cluster = PortBlockCluster::start_single("r1-restart", pool_cfg);
    let r2_cluster = PortBlockCluster::start_single("r2-restart", pool_cfg);
    let r1_leader = r1_cluster.leader();
    let r2_leader = r2_cluster.leader();

    r1_leader
        .register_address(next_req_id(), PoolId::Shared, region1_ip, region1_id)
        .unwrap();
    let r1_block = r1_leader
        .assign_placement(next_req_id(), job_a, PoolId::Shared, 1_000)
        .unwrap();
    r2_leader
        .register_address(next_req_id(), PoolId::Shared, region2_ip, region2_id)
        .unwrap();

    let internet_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let internet_addr = internet_sock.local_addr().unwrap();

    let r1_intra_key = [0xC1u8; 32];
    let r2_intra_key = [0xD2u8; 32];
    let key_1_to_2 = [0x34u8; 32];
    let key_2_to_1 = [0x43u8; 32];

    let shared_dir = Arc::new(InMemoryDirectory::new(1024, 64));

    let mut edge1 = spawn_regional_edge(
        region1_id,
        region1_ip,
        r1_intra_key,
        r1_leader.lookup(),
        Arc::clone(&shared_dir),
        internet_addr,
    );
    let edge2 = spawn_regional_edge(
        region2_id,
        region2_ip,
        r2_intra_key,
        r2_leader.lookup(),
        Arc::clone(&shared_dir),
        internet_addr,
    );

    edge1.add_remote_region_peer(RemoteRegionPeer {
        region_id: region2_id,
        peer_edge_addr: edge2.inter_region_addr(),
        key_id: 7,
        tx_key: key_1_to_2,
        rx_key: key_2_to_1,
    });
    edge2.add_remote_region_peer(RemoteRegionPeer {
        region_id: region1_id,
        peer_edge_addr: edge1.inter_region_addr(),
        key_id: 7,
        tx_key: key_2_to_1,
        rx_key: key_1_to_2,
    });
    edge2.register_remote_public_ip(IpAddr::V4(region1_ip), region1_id);

    // Sandbox A is already evacuated to Worker 2 (Region 2) holding Region 1's egress block.
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(rvisor_worker_switch::MockUpstreamResolver::new());
    let clock = Arc::new(ManualClock::new(10_000));

    let sw2 = spawn_switch(
        2,
        region2_id,
        edge2.tunnel_addr(),
        Arc::clone(&locations),
        Arc::clone(&aliases),
        Arc::clone(&upstream),
        Arc::clone(&clock),
        r2_intra_key,
    );

    let (port2, warden_nic2) = SharedMemNicPort::pair().unwrap();
    let port2 = Arc::new(port2);
    sw2.register_sandbox(SandboxRegistration {
        job_id: job_a,
        tenant_id,
        network_id,
        epoch: PlacementEpoch(2),
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![SwitchEgressBlock {
            public_ipv4: r1_block.public_ip,
            port_base: r1_block.port_start,
            port_len: r1_block.port_count,
            region_id: region2_id,
        }],
        dedicated_ingress_ips: vec![],
        egress_policy: EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(192, 0, 2, 0), 24)]),
        rate_limits: RateLimits::UNLIMITED,
        nic: Arc::clone(&port2) as Arc<dyn NicPort>,
        imported_state: None,
    })
    .unwrap();

    shared_dir.set_location(
        job_a,
        LookupResult::Found(SandboxLocation {
            job_id: job_a,
            worker_id: 2,
            worker_addr: sw2.local_tunnel_addr(),
            epoch: PlacementEpoch(2),
            network_id,
            region_id: region2_id,
        }),
    );

    let tcp_cfg = TcpConfig::default();
    let ident_a = SandboxNetworkIdentity::new_default(to_net_job_id(job_a));
    let stack_a = NetStack::new(ident_a, 4, tcp_cfg);
    stack_a.add_egress_block(EgressPortBlock::new(
        region1_id,
        r1_block.public_ip,
        r1_block.port_start,
        r1_block.port_count,
    ));
    let mut node_a = WardenNetNode::new(stack_a, warden_nic2, 1_000_000);

    let mut internet_peer = MultiRegionInternetPeer::new(server_ip, internet_sock, tcp_cfg);
    internet_peer.set_route(region1_ip, edge1.internet_addr());
    internet_peer.set_route(region2_ip, edge2.internet_addr());

    let listen_sock = internet_peer.stack.tcp_socket(AF_INET).unwrap();
    internet_peer
        .stack
        .tcp_bind(
            listen_sock,
            NetSocketAddr::new(IpAddrBytes::from_v4(server_ip), server_port),
        )
        .unwrap();
    internet_peer.stack.tcp_listen(listen_sock, 8).unwrap();

    // Establish evacuated TCP connection flowing through Edge 1 <-> Edge 2 ChaCha20-Poly1305 relay.
    let guest_sock = node_a.stack.tcp_socket(AF_INET).unwrap();
    let _ = node_a.stack.tcp_connect(
        guest_sock,
        NetSocketAddr::new(IpAddrBytes::from_v4(server_ip), server_port),
        node_a.now_us,
    );

    let mut server_sock: Option<TcpSocketId> = None;
    pump_until(
        &mut [&mut node_a],
        &[&sw2],
        &mut internet_peer,
        Duration::from_secs(5),
        |nodes, peer| {
            if server_sock.is_none()
                && let Ok((id, _)) = peer.stack.tcp_accept(listen_sock)
            {
                server_sock = Some(id);
            }
            server_sock.is_some()
                && nodes[0].stack.tcp_state(guest_sock) == Some(TcpState::Established)
        },
    );
    let server_sock = server_sock.unwrap();

    // Exchange pre-restart traffic across Edge 1 <-> Edge 2.
    let mut rx_pre_server = Vec::new();
    tcp_send_all_from_guest(
        &mut node_a,
        guest_sock,
        b"pre-edge1-restart-from-guest",
        &[&sw2],
        &mut internet_peer,
        server_sock,
        &mut rx_pre_server,
    );
    assert_eq!(rx_pre_server, b"pre-edge1-restart-from-guest");

    let mut rx_pre_guest = Vec::new();
    tcp_send_all_from_peer(
        &mut node_a,
        guest_sock,
        b"pre-edge1-restart-from-server",
        &[&sw2],
        &mut internet_peer,
        server_sock,
        &mut rx_pre_guest,
    );
    assert_eq!(rx_pre_guest, b"pre-edge1-restart-from-server");

    let e2_rx_before_restart = edge2.metrics().hairpin_return_received;
    let e2_tx_before_restart = edge2.metrics().hairpin_outbound_sent;
    assert!(e2_rx_before_restart > 0 && e2_tx_before_restart > 0);

    // Shut down Edge 1 and spawn a brand-new Edge 1 instance with the SAME inter-region keys
    // (fresh random nonce salt + wall-clock starting seq per Trap 11).
    edge1.shutdown();
    drop(edge1);

    let edge1_restarted = spawn_regional_edge(
        region1_id,
        region1_ip,
        r1_intra_key,
        r1_leader.lookup(),
        Arc::clone(&shared_dir),
        internet_addr,
    );
    edge1_restarted.add_remote_region_peer(RemoteRegionPeer {
        region_id: region2_id,
        peer_edge_addr: edge2.inter_region_addr(),
        key_id: 7,
        tx_key: key_1_to_2,
        rx_key: key_2_to_1,
    });
    // Update Edge 2's peer address for Region 1 with the SAME key_id & rx_key so Edge 2 preserves
    // its existing RxWindows replay state!
    edge2.add_remote_region_peer(RemoteRegionPeer {
        region_id: region1_id,
        peer_edge_addr: edge1_restarted.inter_region_addr(),
        key_id: 7,
        tx_key: key_2_to_1,
        rx_key: key_1_to_2,
    });
    internet_peer.set_route(region1_ip, edge1_restarted.internet_addr());

    // Continue bidirectional traffic on the exact same live TCP connection!
    let post_guest_payload: Vec<u8> = (0..64 * 1024)
        .map(|i| ((i * 29 + 3) & 0xff) as u8)
        .collect();
    let post_server_payload: Vec<u8> = (0..64 * 1024)
        .map(|i| ((i * 13 + 77) & 0xff) as u8)
        .collect();

    let mut rx_post_server = Vec::with_capacity(post_guest_payload.len());
    tcp_send_all_from_guest(
        &mut node_a,
        guest_sock,
        &post_guest_payload,
        &[&sw2],
        &mut internet_peer,
        server_sock,
        &mut rx_post_server,
    );
    assert_eq!(rx_post_server, post_guest_payload);

    let mut rx_post_guest = Vec::with_capacity(post_server_payload.len());
    tcp_send_all_from_peer(
        &mut node_a,
        guest_sock,
        &post_server_payload,
        &[&sw2],
        &mut internet_peer,
        server_sock,
        &mut rx_post_guest,
    );
    assert_eq!(rx_post_guest, post_server_payload);

    let e2_after = edge2.metrics();
    let e1_after = edge1_restarted.metrics();
    assert!(e2_after.hairpin_return_received > e2_rx_before_restart);
    assert!(e2_after.hairpin_outbound_sent > e2_tx_before_restart);
    assert!(e1_after.hairpin_return_sent > 0 && e1_after.hairpin_outbound_emitted > 0);
    assert_eq!(
        e2_after.hairpin_auth_failures, 0,
        "Edge 2 must have zero AEAD auth failures after Edge 1 restart"
    );
    assert_eq!(
        e2_after.hairpin_replay_rejects, 0,
        "Edge 2 must have zero replay rejects after Edge 1 restart (Trap 11 salt isolation)"
    );
    assert_eq!(e1_after.hairpin_auth_failures, 0);
    assert_eq!(e1_after.hairpin_replay_rejects, 0);
    assert_eq!(
        node_a.stack.tcp_state(guest_sock),
        Some(TcpState::Established)
    );
    assert_eq!(
        internet_peer.stack.tcp_state(server_sock),
        Some(TcpState::Established)
    );

    // Cleanly close the TCP stream.
    let _ = node_a.stack.tcp_close(guest_sock, node_a.now_us);
    let _ = internet_peer
        .stack
        .tcp_close(server_sock, internet_peer.now_us);
    for _ in 0..20 {
        pump_network_once(&mut [&mut node_a], &[&sw2], &mut internet_peer);
    }
}

// ============================================================================
// Test 3: 3-Node Raft Pool Drain Replication, Idempotency & Snapshot Roundtrip
// ============================================================================

#[test]
fn m11_pool_drain_raft_replication_snapshot_and_idempotency() {
    let ip_a = Ipv4Addr::new(198, 51, 100, 50);
    let ip_b = Ipv4Addr::new(198, 51, 100, 51);
    let unregistered_ip = Ipv4Addr::new(198, 51, 100, 99);
    let region_id = 1u16;

    let pool_cfg = PoolConfig {
        port_start: 1024,
        port_end: 1024 + 64 * 4,
        block_size: 64,
        quarantine_ms: 10_000,
    };

    let cluster = PortBlockCluster::start_3node("drain-raft-snap", pool_cfg);
    let leader = cluster.leader();

    leader
        .add_pool(next_req_id(), PoolId::Shared, &[ip_a, ip_b], region_id)
        .expect("register two shared IPs");

    // Allocate one block from ip_a (first in free_queue) for job 1.
    let job1 = JobId::new(3, 1);
    let blk1 = leader
        .assign_placement(next_req_id(), job1, PoolId::Shared, 1_000)
        .expect("allocate blk1");
    assert_eq!(blk1.public_ip, ip_a);

    // Draining an unregistered IP must fail with IpNotRegistered.
    let unreg_err = leader
        .begin_ip_drain(next_req_id(), PoolId::Shared, unregistered_ip, 1_100)
        .expect_err("unregistered IP must fail begin_ip_drain");
    assert_eq!(
        unreg_err,
        ReplicatedAllocatorError::Allocator(AllocatorError::IpNotRegistered(unregistered_ip))
    );

    // Begin draining ip_a with a fixed RequestId, then replay the exact same RequestId idempotently!
    let drain_req_id = next_req_id();
    let status1 = leader
        .begin_ip_drain(drain_req_id, PoolId::Shared, ip_a, 1_200)
        .expect("begin_ip_drain ip_a");
    assert_eq!(
        status1,
        IpDrainStatus {
            public_ip: ip_a,
            registered: true,
            draining: true,
            active_blocks: 1,
            quarantined_blocks: 0,
        }
    );
    let status1_retry = leader
        .begin_ip_drain(drain_req_id, PoolId::Shared, ip_a, 1_250)
        .expect("duplicate RequestId retry must return original reply idempotently");
    assert_eq!(status1_retry, status1);

    // New allocations and worker chunks MUST skip draining ip_a and allocate exclusively from healthy ip_b!
    let job2 = JobId::new(3, 2);
    let blk2 = leader
        .assign_placement(next_req_id(), job2, PoolId::Shared, 1_300)
        .expect("allocate blk2 from healthy ip_b");
    assert_eq!(
        blk2.public_ip, ip_b,
        "allocator must skip draining ip_a in favor of healthy ip_b"
    );

    let chunk = leader
        .allocate_chunk(next_req_id(), 77, PoolId::Shared, 2, 1_400)
        .expect("allocate worker chunk from healthy ip_b");
    assert_eq!(chunk.len(), 2);
    assert!(
        chunk.iter().all(|b| b.public_ip == ip_b),
        "worker chunk must come exclusively from healthy ip_b"
    );

    // Wait for all 3 Raft replicas to apply, then verify snapshot -> restore preserves draining_ips!
    cluster.wait_all_applied(leader.commit_index(), Duration::from_secs(5));
    for (&nid, node) in &cluster.nodes {
        let st_a = node.ip_drain_status(PoolId::Shared, ip_a, 1_400);
        let st_b = node.ip_drain_status(PoolId::Shared, ip_b, 1_400);
        assert!(
            st_a.registered && st_a.draining && st_a.active_blocks == 1,
            "replica {nid} must see ip_a draining: {st_a:?}"
        );
        assert!(
            st_b.registered && !st_b.draining && st_b.active_blocks == 3,
            "replica {nid} must see ip_b healthy with 3 active blocks (1 assigned + 2 chunk): {st_b:?}"
        );
    }

    let snap_bytes = leader.encode_snapshot().expect("encode RVPB v3 snapshot");
    let mut restored_sm = PortBlockStateMachine::new(pool_cfg).unwrap();
    restored_sm
        .restore(&snap_bytes)
        .expect("restore RVPB v3 snapshot into fresh PortBlockStateMachine");
    {
        let handle = restored_sm.shared_handle();
        let mut alloc = handle.write().unwrap();
        let st_a = alloc.ip_drain_status(PoolId::Shared, ip_a, 1_400);
        assert!(
            st_a.registered && st_a.draining && st_a.active_blocks == 1,
            "restored snapshot must preserve draining_ips: {st_a:?}"
        );
        // Only 1 free block remains on healthy ip_b (4 total - 1 assigned - 2 chunk).
        let blk3 = alloc
            .allocate_block(PoolId::Shared, JobId::new(3, 3), 1_500)
            .expect("allocate last healthy block on ip_b after restore");
        assert_eq!(blk3.public_ip, ip_b);
        // Next allocation MUST fail with PoolExhausted (must NOT allocate from draining ip_a!).
        assert_eq!(
            alloc.allocate_block(PoolId::Shared, JobId::new(3, 4), 1_600),
            Err(AllocatorError::PoolExhausted(PoolId::Shared))
        );
    }

    // Premature retirement on healthy ip_b (not draining) or active ip_a must fail.
    assert!(matches!(
        leader.retire_drained_ip(next_req_id(), PoolId::Shared, ip_b, 1_700),
        Err(ReplicatedAllocatorError::Allocator(
            AllocatorError::IpNotDrained {
                public_ip,
                active_blocks: 3,
                quarantined_blocks: 0,
            }
        )) if public_ip == ip_b
    ));
    assert!(matches!(
        leader.retire_drained_ip(next_req_id(), PoolId::Shared, ip_a, 1_700),
        Err(ReplicatedAllocatorError::Allocator(
            AllocatorError::IpNotDrained {
                public_ip,
                active_blocks: 1,
                quarantined_blocks: 0,
            }
        )) if public_ip == ip_a
    ));

    // Release job1's block on ip_a into quarantine, verify premature retire still fails, then
    // expire quarantine and retire ip_a cleanly with RequestId idempotency!
    leader
        .release_block(next_req_id(), blk1.public_ip, blk1.block_index, true, 2_000)
        .expect("release blk1 into quarantine");
    assert!(matches!(
        leader.retire_drained_ip(next_req_id(), PoolId::Shared, ip_a, 5_000),
        Err(ReplicatedAllocatorError::Allocator(
            AllocatorError::IpNotDrained {
                public_ip,
                active_blocks: 0,
                quarantined_blocks: 1,
            }
        )) if public_ip == ip_a
    ));

    let retire_req_id = next_req_id();
    leader
        .retire_drained_ip(retire_req_id, PoolId::Shared, ip_a, 12_001)
        .expect("retire ip_a after quarantine expires");
    // Retry with same RequestId must succeed idempotently (not IpNotRegistered!).
    leader
        .retire_drained_ip(retire_req_id, PoolId::Shared, ip_a, 12_050)
        .expect("duplicate RequestId retry for retire_drained_ip must be idempotent");

    cluster.wait_all_applied(leader.commit_index(), Duration::from_secs(5));
    for (&nid, node) in &cluster.nodes {
        let st_a = node.ip_drain_status(PoolId::Shared, ip_a, 12_050);
        assert!(!st_a.registered, "replica {nid} must have retired ip_a");
        // Healthy ip_b and its existing allocations must be completely unaffected after addr_idx swap_remove!
        assert_eq!(
            node.lookup_owner(ip_b, blk2.port_start),
            LookupResult::Found(job2),
            "replica {nid} must preserve job2 on ip_b after ip_a retirement"
        );
        assert_eq!(node.worker_chunk_blocks(77).len(), 2);
    }

    // Verify snapshot -> restore still works cleanly after retirement + addr_idx remapping!
    let snap_after_retire = leader.encode_snapshot().expect("snapshot after retirement");
    let mut restored_after = PortBlockStateMachine::new(pool_cfg).unwrap();
    restored_after
        .restore(&snap_after_retire)
        .expect("restore snapshot after retirement");
    assert_eq!(
        restored_after
            .shared_handle()
            .read()
            .unwrap()
            .lookup_owner(ip_b, blk2.port_start),
        Some(job2)
    );
    // Also verify wire codec roundtrip for BeginIpDrain and RetireDrainedIp directly.
    let cmd_begin = AllocatorCommand::BeginIpDrain {
        pool: PoolId::Shared,
        public_ip: ip_b,
    };
    let enc_begin = cmd_begin.encode(42).unwrap();
    assert_eq!(
        AllocatorCommand::decode(&enc_begin).unwrap(),
        (42, cmd_begin)
    );

    let cmd_retire = AllocatorCommand::RetireDrainedIp {
        pool: PoolId::Shared,
        public_ip: ip_b,
    };
    let enc_retire = cmd_retire.encode(99).unwrap();
    assert_eq!(
        AllocatorCommand::decode(&enc_retire).unwrap(),
        (99, cmd_retire)
    );
    let _ = (
        DEFAULT_LOCAL_IPV4,
        AllocatorEvent::IpRetired {
            pool: PoolId::Shared,
            public_ip: ip_b,
        },
    );
}
