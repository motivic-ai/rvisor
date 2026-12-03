#![forbid(unsafe_code)]

//! M11 Unplanned Region Blackout Cutover, Epoch Fencing, & 80-bit `JobId` Regional IPv6 E2E Suite (`#799`).
//!
//! Exercises real multi-region `EdgeUdpNode` + `Switch` + `NetStack` UDP dataplane flows:
//! 1. Live cross-region TCP traffic -> unplanned `RegionState::Blackout` -> immediate origin-relay
//!    eviction, stale-epoch downgrade rejection, and epoch-fenced dropping of late/resurrected
//!    pre-blackout packets (`blackout_fenced_packets > 0`).
//! 2. Rescheduled `spot`/`batch` job cutover from blacked-out Region A to healthy Region B at a
//!    higher `PlacementEpoch`, with `ReplicatedPortBlockGroup` IPv4 pool draining and split-brain
//!    hijack prevention.
//! 3. Safe recovery `Blackout(10) -> Recovering(11) -> Healthy(11)` enforcing Pitfall #11 (retired
//!    pre-blackout `(key_id, rx_key)` permanently rejected), fresh-key cross-region TCP recovery,
//!    and permanent fencing of late pre-blackout packets.
//! 4. 80-bit `JobId` `(region_id, local_shard)` bijective IPv6 verification across both data
//!    (`fd00:7276:0000::/48`) and control (`fd00:7276:0001::/48`) prefixes + `EdgeRouter` O(1)
//!    home-region hint + JSON wire parsing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::blackout::{
    BlackoutAction, BlackoutError, DEFAULT_DATA_PREFIX_48, JobIdRegionPartition,
    PeerRegistrationError, RegionState, RegionStatusEvent, derive_data_ipv6,
    drain_blackout_region_in_group, extract_home_region_default_prefixes,
    extract_job_id_from_data_ipv6, extract_job_id_from_ipv6, parse_region_status_list_json,
};
use rvisor_infra_edge::control_stream::{DEFAULT_CONTROL_PREFIX_48, derive_control_ipv6};
use rvisor_infra_edge::crypto::derive_relay_subkey;
use rvisor_infra_edge::packet::build_ipv4_udp_packet;
use rvisor_infra_edge::port_blocks::{PoolConfig, PoolId, ReplicatedPortBlockGroup};
use rvisor_infra_edge::router::{
    DEFAULT_UDP_SOCKET_BUF_BYTES as EDGE_DEFAULT_UDP_SOCKET_BUF_BYTES, EdgeRouter,
    EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory, LookupResult, RemoteRegionPeer,
    SandboxLocation, configure_udp_socket_buffers as configure_edge_udp_socket_buffers,
};
use rvisor_infra_edge::tunnel::{
    RelayEnvelopePrefix, TunnelFlags, TunnelHeader, seal_hairpin_frame,
};
use rvisor_infra_log::raft::{ClusterConfig, NodeId, RaftConfig, WalDurability};
use rvisor_kernel_net::abi::{AF_INET, SandboxEpoch};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_PRIVATE_PREFIX, JobId as NetJobId, SandboxNetworkIdentity,
};
use rvisor_kernel_net::nat::EgressPortBlock;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::nic::{
    CapturedFrame, NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_RX_CSUM,
    NicFrameMeta as NetNicMeta, VecTxSink,
};
use rvisor_protocol::{JobId, PlacementEpoch, RequestId};
use rvisor_ring::NicFrameMeta as RingNicMeta;
use rvisor_worker_switch::{
    AliasDirectory, EgressBlock as SwitchEgressBlock, EgressPolicy, InMemoryAliasDirectory,
    InMemoryLocationDirectory, IpCidr, LocationEntry, LocationLookup, ManualClock, MeshSet,
    MonotonicClock, NicFrame, NicFrameFlags, NicPort, RateLimits, SandboxRegistration,
    SharedMemNicPort, Switch, SwitchConfig, UdpTunnelTransport, UpstreamResolver,
    WardenShmNicHandle,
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
const fn net_v4(ip: Ipv4Addr, port: u16) -> NetSocketAddr {
    let [a, b, c, d] = ip.octets();
    NetSocketAddr::v4(a, b, c, d, port)
}

#[inline]
fn net_meta_to_ring_meta(m: NetNicMeta) -> RingNicMeta {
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

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-m11-blackout-{label}-{}-{seq}",
            std::process::id()
        ));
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

struct SinglePortBlockGroup {
    group: Arc<ReplicatedPortBlockGroup>,
    _temp_dir: TempDirGuard,
}

impl SinglePortBlockGroup {
    fn start(label: &str, pool_cfg: PoolConfig) -> Self {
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
        let group = Arc::new(
            ReplicatedPortBlockGroup::spawn(pool_cfg, raft_cfg, Some(bound))
                .expect("spawn ReplicatedPortBlockGroup"),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while !group.is_leader() {
            assert!(Instant::now() < deadline, "raft leader election timed out");
            thread::sleep(Duration::from_millis(5));
        }
        Self {
            group,
            _temp_dir: temp_dir,
        }
    }
}

impl Drop for SinglePortBlockGroup {
    fn drop(&mut self) {
        self.group.shutdown();
    }
}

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
}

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
            NetJobId::new(99, 1),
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
            if let Some(&target_edge) = self.routes.get(&dst_ip) {
                self.udp_sock
                    .send_to(&frame.bytes, target_edge)
                    .expect("internet peer send_to edge");
                work += 1;
            }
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

fn spawn_regional_edge(
    region_id: u16,
    shared_ip: Ipv4Addr,
    intra_region_key: [u8; 32],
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
    let router = EdgeRouter::new(cfg, dir.clone(), dir.clone(), dir);
    EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(internet_peer_addr),
    )
    .expect("spawn regional EdgeUdpNode")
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
    let target_len = peer_rx_out.len() + data.len();
    let deadline = Instant::now() + Duration::from_secs(15);
    while off < data.len() || peer_rx_out.len() < target_len {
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
            "timed out sending guest->peer TCP payload (sent {off}/{}, received {}/{target_len})",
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
    let target_len = guest_rx_out.len() + data.len();
    let deadline = Instant::now() + Duration::from_secs(15);
    while off < data.len() || guest_rx_out.len() < target_len {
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
            "timed out sending peer->guest TCP payload (sent {off}/{}, received {}/{target_len})",
            data.len(),
            guest_rx_out.len()
        );
    }
}

// ============================================================================
// Test 1: Live Cross-Region Traffic -> Unplanned Blackout -> Immediate Eviction & Fencing
// ============================================================================

#[test]
fn m11_unplanned_region_blackout_evicts_relay_peer_and_fences_resurrected_packets() {
    let region_a = 1u16;
    let region_b = 2u16;
    let region_a_ip = Ipv4Addr::new(198, 51, 100, 10);
    let region_b_ip = Ipv4Addr::new(203, 0, 113, 20);
    let server_ip = Ipv4Addr::new(192, 0, 2, 50);
    let server_port = 8443u16;

    let tenant_id = 7u64;
    let network_id = 101u64;
    let job_hairpin = JobId::new((region_a << 8) | 1, 1001);
    let job_in_a = JobId::new((region_a << 8) | 2, 1002);

    let internet_sock = UdpSocket::bind("127.0.0.1:0").expect("bind internet peer udp");
    let internet_addr = internet_sock.local_addr().unwrap();

    let r_a_intra_key = [0xA1u8; 32];
    let r_b_intra_key = [0xB2u8; 32];
    let key_a_to_b = [0x12u8; 32];
    let key_b_to_a = [0x21u8; 32];

    let dir_a = Arc::new(InMemoryDirectory::new(1024, 64));
    let dir_b = Arc::new(InMemoryDirectory::new(1024, 64));
    dir_a.set_port_block(region_a_ip, 0, LookupResult::Found(job_hairpin));

    let edge_a = spawn_regional_edge(
        region_a,
        region_a_ip,
        r_a_intra_key,
        Arc::clone(&dir_a),
        internet_addr,
    );
    let edge_b = spawn_regional_edge(
        region_b,
        region_b_ip,
        r_b_intra_key,
        Arc::clone(&dir_b),
        internet_addr,
    );

    edge_a
        .try_add_remote_region_peer(RemoteRegionPeer {
            region_id: region_b,
            peer_edge_addr: edge_b.inter_region_addr(),
            key_id: 1,
            tx_key: key_a_to_b,
            rx_key: key_b_to_a,
        })
        .expect("register region_b on edge_a");
    edge_b
        .try_add_remote_region_peer(RemoteRegionPeer {
            region_id: region_a,
            peer_edge_addr: edge_a.inter_region_addr(),
            key_id: 1,
            tx_key: key_b_to_a,
            rx_key: key_a_to_b,
        })
        .expect("register region_a on edge_b");
    edge_b.register_remote_public_ip(IpAddr::V4(region_a_ip), region_a);

    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(rvisor_worker_switch::MockUpstreamResolver::new());
    let clock = Arc::new(ManualClock::new(10_000));

    let sw_b = spawn_switch(
        2,
        region_b,
        edge_b.tunnel_addr(),
        Arc::clone(&locations),
        Arc::clone(&aliases),
        Arc::clone(&upstream),
        Arc::clone(&clock),
        r_b_intra_key,
    );

    // Place `job_hairpin` on Worker 2 in Region B using Region A's egress block (cross-region hairpin).
    let (port_b, warden_nic_b) = SharedMemNicPort::pair().expect("shm nic pair");
    let port_b = Arc::new(port_b);
    let sw_r_a_block = SwitchEgressBlock {
        public_ipv4: region_a_ip,
        port_base: 1024,
        port_len: 64,
        // Route intra-region to local Edge B; Edge B's `remote_public_ip_regions`
        // relays `region_a_ip` over the L10 ChaCha20-Poly1305 tunnel to Edge A.
        region_id: region_b,
    };
    let egress_policy = EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(192, 0, 2, 0), 24)]);
    sw_b.register_sandbox(SandboxRegistration {
        job_id: job_hairpin,
        tenant_id,
        network_id,
        epoch: PlacementEpoch(2),
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![sw_r_a_block],
        dedicated_ingress_ips: vec![],
        egress_policy,
        rate_limits: RateLimits::UNLIMITED,
        nic: Arc::clone(&port_b) as Arc<dyn NicPort>,
        imported_state: None,
    })
    .expect("register job_hairpin on sw_b");

    let loc_b = SandboxLocation {
        job_id: job_hairpin,
        worker_id: 2,
        worker_addr: sw_b.local_tunnel_addr(),
        epoch: PlacementEpoch(2),
        network_id,
        region_id: region_b,
    };
    dir_a.set_location(job_hairpin, LookupResult::Found(loc_b.clone()));
    dir_b.set_location(job_hairpin, LookupResult::Found(loc_b));

    // Also cache a route on `edge_b` pointing to a job currently running in Region A.
    assert!(edge_b.update_location_cache(SandboxLocation {
        job_id: job_in_a,
        worker_id: 1,
        worker_addr: "127.0.0.1:41001".parse().unwrap(),
        epoch: PlacementEpoch(1),
        network_id,
        region_id: region_a,
    }));
    assert!(edge_b.cached_location(job_in_a).is_some());

    let tcp_cfg = TcpConfig::default();
    let ident = SandboxNetworkIdentity::new_default(to_net_job_id(job_hairpin));
    let stack = NetStack::new(ident, 4, tcp_cfg);
    stack.add_egress_block(EgressPortBlock::new(region_a, region_a_ip, 1024, 64));
    let mut node_b = WardenNetNode::new(stack, warden_nic_b, 1_000_000);

    let mut peer = MultiRegionInternetPeer::new(server_ip, internet_sock, tcp_cfg);
    peer.set_route(region_a_ip, edge_a.internet_addr());
    peer.set_route(region_b_ip, edge_b.internet_addr());

    let listen_sock = peer.stack.tcp_socket(AF_INET).expect("peer listen socket");
    peer.stack
        .tcp_bind(listen_sock, net_v4(server_ip, server_port))
        .expect("peer bind");
    peer.stack.tcp_listen(listen_sock, 16).expect("peer listen");

    // Establish a live bidirectional cross-region TCP connection and exchange data.
    let guest_sock = node_b.stack.tcp_socket(AF_INET).expect("guest socket");
    node_b
        .stack
        .tcp_connect(guest_sock, net_v4(server_ip, server_port), node_b.now_us)
        .expect("guest connect");

    let mut peer_sock = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while peer_sock.is_none() || node_b.stack.tcp_state(guest_sock) != Some(TcpState::Established) {
        pump_network_once(&mut [&mut node_b], &[&sw_b], &mut peer);
        if peer_sock.is_none()
            && let Ok((accepted, _)) = peer.stack.tcp_accept(listen_sock)
        {
            peer_sock = Some(accepted);
        }
        assert!(
            Instant::now() < deadline,
            "TCP handshake timed out (peer_sock={}, guest_state={:?}, edge_a={:?}, edge_b={:?})",
            peer_sock.is_some(),
            node_b.stack.tcp_state(guest_sock),
            edge_a.metrics(),
            edge_b.metrics()
        );
        thread::sleep(Duration::from_millis(1));
    }
    let peer_sock = peer_sock.unwrap();

    let mut peer_rx = Vec::new();
    let mut guest_rx = Vec::new();
    tcp_send_all_from_guest(
        &mut node_b,
        guest_sock,
        b"live-cross-region-ping",
        &[&sw_b],
        &mut peer,
        peer_sock,
        &mut peer_rx,
    );
    assert_eq!(peer_rx, b"live-cross-region-ping");
    tcp_send_all_from_peer(
        &mut node_b,
        guest_sock,
        b"live-cross-region-pong",
        &[&sw_b],
        &mut peer,
        peer_sock,
        &mut guest_rx,
    );
    assert_eq!(guest_rx, b"live-cross-region-pong");

    let pre_metrics = edge_b.metrics();
    assert!(pre_metrics.hairpin_return_received > 0);
    assert!(pre_metrics.hairpin_outbound_sent > 0);

    // Trigger unplanned Region A Blackout at epoch 10 on Region B!
    let blackout_ev = RegionStatusEvent {
        region_id: region_a,
        state: RegionState::Blackout,
        epoch: 10,
        updated_at_unix_ms: 1_700_000_010_000,
    };
    let action = edge_b
        .apply_region_status(blackout_ev)
        .expect("apply blackout");
    assert_eq!(
        action,
        BlackoutAction::BlackoutApplied {
            region_id: region_a,
            epoch: 10,
            evicted_peer: true,
            evicted_routes: 1,
        }
    );
    assert!(edge_b.is_region_blacked_out(region_a));
    assert!(edge_b.cached_location(job_in_a).is_none());
    assert_eq!(edge_b.metrics().blackout_evicted_routes, 1);
    assert_eq!(edge_b.blackout_counters().blackout_evicted_routes, 1);

    // Stale-epoch downgrades (epoch <= 10) must be rejected!
    assert_eq!(
        edge_b
            .apply_region_status(RegionStatusEvent {
                region_id: region_a,
                state: RegionState::Healthy,
                epoch: 10,
                updated_at_unix_ms: 1_700_000_010_001,
            })
            .unwrap_err(),
        BlackoutError::RecoveryRequiresHigherEpoch {
            region_id: region_a,
            blackout_epoch: 10,
            event_epoch: 10,
        }
    );
    assert_eq!(
        edge_b
            .apply_region_status(RegionStatusEvent {
                region_id: region_a,
                state: RegionState::Recovering,
                epoch: 10,
                updated_at_unix_ms: 1_700_000_010_002,
            })
            .unwrap_err(),
        BlackoutError::RecoveryRequiresHigherEpoch {
            region_id: region_a,
            blackout_epoch: 10,
            event_epoch: 10,
        }
    );
    assert_eq!(
        edge_b
            .apply_region_status(RegionStatusEvent {
                region_id: region_a,
                state: RegionState::Blackout,
                epoch: 9,
                updated_at_unix_ms: 1_700_000_010_003,
            })
            .unwrap_err(),
        BlackoutError::StaleEpoch {
            region_id: region_a,
            current_epoch: 10,
            event_epoch: 9,
        }
    );

    // Re-registering Region A while blacked out must be rejected.
    assert_eq!(
        edge_b
            .try_add_remote_region_peer(RemoteRegionPeer {
                region_id: region_a,
                peer_edge_addr: edge_a.inter_region_addr(),
                key_id: 2,
                tx_key: [0x99u8; 32],
                rx_key: [0x88u8; 32],
            })
            .unwrap_err(),
        PeerRegistrationError::RegionBlackedOut {
            region_id: region_a,
            blackout_epoch: 10,
        }
    );

    // Simulate late/resurrected packets from Region A using its pre-blackout keys (`key_id = 1`).
    // Use a >MSS payload so TCP transmits immediately without waiting on Nagle/delayed-ACK.
    let guest_rx_before = guest_rx.len();
    let resurrected_payload = vec![0xABu8; 2048];
    let _ = peer
        .stack
        .tcp_send(peer_sock, &resurrected_payload, peer.now_us);
    let _ = node_b
        .stack
        .tcp_send(guest_sock, b"outbound-to-dead-region-a", node_b.now_us);

    let fence_deadline = Instant::now() + Duration::from_secs(3);
    while edge_b.blackout_counters().blackout_fenced_packets == 0
        || edge_b.blackout_counters().blackout_relay_drops == 0
    {
        pump_network_once(&mut [&mut node_b], &[&sw_b], &mut peer);
        peer.now_us += 5_000;
        let _ = peer.stack.poll_timers(peer.now_us);
        node_b.advance_and_poll_timers(5_000);
        tcp_drain_nonblocking(&node_b.stack, guest_sock, node_b.now_us, &mut guest_rx);
        assert!(
            Instant::now() < fence_deadline,
            "expected Region B to fence inbound Region A packets and drop outbound relays (counters={:?}, edge_a={:?}, edge_b={:?})",
            edge_b.blackout_counters(),
            edge_a.metrics(),
            edge_b.metrics()
        );
        thread::sleep(Duration::from_millis(2));
    }

    assert!(edge_b.metrics().blackout_fenced_packets > 0);
    assert!(edge_b.blackout_counters().blackout_fenced_packets > 0);
    assert!(edge_b.metrics().blackout_relay_drops > 0);
    assert!(edge_b.blackout_counters().blackout_relay_drops > 0);
    assert_eq!(
        guest_rx.len(),
        guest_rx_before,
        "resurrected Region A packets must never reach guest in Region B"
    );
}

// ============================================================================
// Test 2: Rescheduled Spot/Batch Job Cutover to Healthy Peer Region + Pool Drain
// ============================================================================

#[test]
fn m11_rescheduled_spot_job_cuts_over_to_healthy_region_and_drains_blackout_ip_pool() {
    let region_a = 1u16;
    let region_b = 2u16;
    let region_a_ip = Ipv4Addr::new(198, 51, 100, 10);
    let region_b_ip = Ipv4Addr::new(203, 0, 113, 20);
    let server_ip = Ipv4Addr::new(192, 0, 2, 60);
    let server_port = 9443u16;

    let tenant_id = 11u64;
    let network_id = 202u64;
    let job_spot = JobId::new((region_a << 8) | 3, 5001);

    let pool_cfg = PoolConfig {
        port_start: 1024,
        port_end: 1024 + 64 * 4,
        block_size: 64,
        quarantine_ms: 5_000,
    };
    let pb = SinglePortBlockGroup::start("spot-cutover", pool_cfg);
    pb.group
        .register_address(next_req_id(), PoolId::Shared, region_a_ip, region_a)
        .expect("register region_a IP");
    pb.group
        .register_address(next_req_id(), PoolId::Shared, region_b_ip, region_b)
        .expect("register region_b IP");

    // Job initially placed in Region A at PlacementEpoch(1) with a Region A egress block.
    let orig_block = pb
        .group
        .assign_placement(next_req_id(), job_spot, PoolId::Shared, 1_000)
        .expect("assign initial block in region_a");
    assert_eq!(orig_block.public_ip, region_a_ip);

    let internet_sock = UdpSocket::bind("127.0.0.1:0").expect("bind internet peer udp");
    let internet_addr = internet_sock.local_addr().unwrap();

    let r_b_intra_key = [0xC4u8; 32];
    let key_a_to_b = [0x33u8; 32];
    let key_b_to_a = [0x44u8; 32];

    let dir_b = Arc::new(InMemoryDirectory::new(1024, 64));
    let mut shared_b = HashSet::new();
    shared_b.insert(region_b_ip);
    let router_b = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_b,
            shared_egress_ips: shared_b,
            intra_region_key: Some(r_b_intra_key),
            ..EdgeRouterConfig::default()
        },
        dir_b.clone(),
        Arc::new(pb.group.lookup()),
        dir_b.clone(),
    );
    let edge_b = EdgeUdpNode::spawn(
        router_b,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(internet_addr),
    )
    .expect("spawn edge_b");

    // Seed Region A peer and stale Region A placement for `job_spot` on `edge_b`.
    edge_b
        .try_add_remote_region_peer(RemoteRegionPeer {
            region_id: region_a,
            peer_edge_addr: "127.0.0.1:9".parse().unwrap(),
            key_id: 1,
            tx_key: key_b_to_a,
            rx_key: key_a_to_b,
        })
        .unwrap();
    let old_loc_a = SandboxLocation {
        job_id: job_spot,
        worker_id: 10,
        worker_addr: "127.0.0.1:41010".parse().unwrap(),
        epoch: PlacementEpoch(1),
        network_id,
        region_id: region_a,
    };
    assert!(edge_b.update_location_cache(old_loc_a.clone()));

    // Region A enters Blackout at epoch 10!
    let blackout_ev = RegionStatusEvent {
        region_id: region_a,
        state: RegionState::Blackout,
        epoch: 10,
        updated_at_unix_ms: 2_000,
    };
    let act = edge_b.apply_region_status(blackout_ev).unwrap();
    assert_eq!(
        act,
        BlackoutAction::BlackoutApplied {
            region_id: region_a,
            epoch: 10,
            evicted_peer: true,
            evicted_routes: 1,
        }
    );

    // Drain Region A's IPv4 addresses in the replicated port-block allocator!
    let drained = drain_blackout_region_in_group(&pb.group, blackout_ev, 2_000, next_req_id)
        .expect("drain region_a IPs");
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].public_ip, region_a_ip);
    assert!(drained[0].draining);

    // Reschedule `job_spot` into healthy Region B at higher PlacementEpoch(2) with a fresh block.
    // Because Region A's IP is draining, the allocator MUST pick Region B's healthy IPv4!
    let new_block = pb
        .group
        .assign_placement(next_req_id(), job_spot, PoolId::Shared, 2_100)
        .expect("assign healthy region_b block");
    assert_eq!(new_block.public_ip, region_b_ip);
    assert_eq!(new_block.region_id, region_b);

    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(rvisor_worker_switch::MockUpstreamResolver::new());
    let clock = Arc::new(ManualClock::new(20_000));
    let sw_b = spawn_switch(
        20,
        region_b,
        edge_b.tunnel_addr(),
        Arc::clone(&locations),
        Arc::clone(&aliases),
        Arc::clone(&upstream),
        Arc::clone(&clock),
        r_b_intra_key,
    );

    let (port_b, warden_nic_b) = SharedMemNicPort::pair().expect("shm nic pair");
    let port_b = Arc::new(port_b);
    sw_b.register_sandbox(SandboxRegistration {
        job_id: job_spot,
        tenant_id,
        network_id,
        epoch: PlacementEpoch(2),
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![SwitchEgressBlock {
            public_ipv4: new_block.public_ip,
            port_base: new_block.port_start,
            port_len: new_block.port_count,
            region_id: region_b,
        }],
        dedicated_ingress_ips: vec![],
        egress_policy: EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(192, 0, 2, 0), 24)]),
        rate_limits: RateLimits::UNLIMITED,
        nic: Arc::clone(&port_b) as Arc<dyn NicPort>,
        imported_state: None,
    })
    .expect("register rescheduled job_spot on sw_b");

    let new_loc_b = SandboxLocation {
        job_id: job_spot,
        worker_id: 20,
        worker_addr: sw_b.local_tunnel_addr(),
        epoch: PlacementEpoch(2),
        network_id,
        region_id: region_b,
    };
    dir_b.set_location(job_spot, LookupResult::Found(new_loc_b.clone()));
    locations.upsert(LocationEntry {
        job_id: job_spot,
        worker_id: 20,
        worker_addr: sw_b.local_tunnel_addr(),
        region_id: region_b,
        epoch: PlacementEpoch(2),
        tenant_id,
        environment_id: 0,
        network_id,
        mesh_ids: MeshSet::EMPTY,
    });
    assert!(edge_b.update_location_cache(new_loc_b.clone()));

    // Stale placement from resurrected Region A (both old epoch 1 and even higher epoch 5 while
    // Region A is blacked out) MUST be rejected and cannot hijack `job_spot`!
    assert!(!edge_b.update_location_cache(old_loc_a));
    assert!(!edge_b.update_location_cache(SandboxLocation {
        job_id: job_spot,
        worker_id: 10,
        worker_addr: "127.0.0.1:41010".parse().unwrap(),
        epoch: PlacementEpoch(5),
        network_id,
        region_id: region_a,
    }));
    assert_eq!(edge_b.cached_location(job_spot), Some(new_loc_b));

    // Also blast a forged/resurrected inter-region packet from Region A at `edge_b` to prove it
    // is fenced while live TCP traffic on the rescheduled Region B job flows cleanly.
    let rogue_sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rogue_inner = build_ipv4_udp_packet(server_ip, region_a_ip, 5555, 1024, b"rogue");
    let rogue_hdr = TunnelHeader::data(
        job_spot,
        network_id,
        PlacementEpoch(1),
        region_a,
        region_b,
        TunnelFlags::HAIRPIN_RETURN,
        0,
    );
    let rogue_frame = seal_hairpin_frame(
        &rogue_hdr,
        &derive_relay_subkey(&key_a_to_b, region_a, region_b, 1, &[0xde; 16]),
        RelayEnvelopePrefix {
            key_id: 1,
            sender: [0xde; 16],
            seq: 99,
        },
        &rogue_inner,
    )
    .unwrap();
    rogue_sender
        .send_to(&rogue_frame, edge_b.inter_region_addr())
        .unwrap();

    // Establish live bidirectional TCP on rescheduled `job_spot` in Region B!
    let tcp_cfg = TcpConfig::default();
    let ident = SandboxNetworkIdentity::new_default(to_net_job_id(job_spot));
    let stack = NetStack::new(ident, 4, tcp_cfg);
    stack.add_egress_block(EgressPortBlock::new(
        region_b,
        new_block.public_ip,
        new_block.port_start,
        new_block.port_count,
    ));
    let mut node_b = WardenNetNode::new(stack, warden_nic_b, 1_000_000);

    let mut peer = MultiRegionInternetPeer::new(server_ip, internet_sock, tcp_cfg);
    peer.set_route(region_b_ip, edge_b.internet_addr());

    let listen_sock = peer.stack.tcp_socket(AF_INET).unwrap();
    peer.stack
        .tcp_bind(listen_sock, net_v4(server_ip, server_port))
        .unwrap();
    peer.stack.tcp_listen(listen_sock, 16).unwrap();

    let guest_sock = node_b.stack.tcp_socket(AF_INET).unwrap();
    node_b
        .stack
        .tcp_connect(guest_sock, net_v4(server_ip, server_port), node_b.now_us)
        .unwrap();

    let mut peer_sock = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while peer_sock.is_none() || node_b.stack.tcp_state(guest_sock) != Some(TcpState::Established) {
        pump_network_once(&mut [&mut node_b], &[&sw_b], &mut peer);
        if peer_sock.is_none()
            && let Ok((accepted, _)) = peer.stack.tcp_accept(listen_sock)
        {
            peer_sock = Some(accepted);
        }
        assert!(Instant::now() < deadline, "cutover TCP handshake timed out");
        thread::sleep(Duration::from_millis(1));
    }
    let peer_sock = peer_sock.unwrap();

    let mut peer_rx = Vec::new();
    let mut guest_rx = Vec::new();
    tcp_send_all_from_guest(
        &mut node_b,
        guest_sock,
        b"rescheduled-spot-job-outbound-ok",
        &[&sw_b],
        &mut peer,
        peer_sock,
        &mut peer_rx,
    );
    assert_eq!(peer_rx, b"rescheduled-spot-job-outbound-ok");

    tcp_send_all_from_peer(
        &mut node_b,
        guest_sock,
        b"rescheduled-spot-job-inbound-ok",
        &[&sw_b],
        &mut peer,
        peer_sock,
        &mut guest_rx,
    );
    assert_eq!(guest_rx, b"rescheduled-spot-job-inbound-ok");

    // Confirm the rogue Region A packet was fenced and counted.
    let fence_deadline = Instant::now() + Duration::from_secs(2);
    while edge_b.blackout_counters().blackout_fenced_packets == 0 {
        assert!(Instant::now() < fence_deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(edge_b.metrics().blackout_fenced_packets >= 1);
}

// ============================================================================
// Test 3: Safe Recovery at Strictly Higher Epoch E + 1 with Fresh Relay Keys
// ============================================================================

#[test]
fn m11_safe_recovery_at_higher_epoch_requires_fresh_keys_and_fences_pre_blackout_packets() {
    let region_a = 1u16;
    let region_b = 2u16;
    let region_a_ip = Ipv4Addr::new(198, 51, 100, 30);
    let region_b_ip = Ipv4Addr::new(203, 0, 113, 40);
    let server_ip = Ipv4Addr::new(192, 0, 2, 70);
    let server_port = 7443u16;

    let tenant_id = 19u64;
    let network_id = 303u64;
    let job_id = JobId::new((region_a << 8) | 5, 7001);

    let internet_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let internet_addr = internet_sock.local_addr().unwrap();

    let r_a_intra_key = [0xD1u8; 32];
    let r_b_intra_key = [0xE2u8; 32];
    let key_a_to_b_v1 = [0x11u8; 32];
    let key_b_to_a_v1 = [0x22u8; 32];
    let key_a_to_b_v2 = [0x55u8; 32];
    let key_b_to_a_v2 = [0x66u8; 32];

    let dir_a = Arc::new(InMemoryDirectory::new(1024, 64));
    let dir_b = Arc::new(InMemoryDirectory::new(1024, 64));
    dir_a.set_port_block(region_a_ip, 0, LookupResult::Found(job_id));

    let edge_a = spawn_regional_edge(
        region_a,
        region_a_ip,
        r_a_intra_key,
        Arc::clone(&dir_a),
        internet_addr,
    );
    let edge_b = spawn_regional_edge(
        region_b,
        region_b_ip,
        r_b_intra_key,
        Arc::clone(&dir_b),
        internet_addr,
    );

    // Initial pre-blackout keys (key_id = 1).
    edge_a
        .try_add_remote_region_peer(RemoteRegionPeer {
            region_id: region_b,
            peer_edge_addr: edge_b.inter_region_addr(),
            key_id: 1,
            tx_key: key_a_to_b_v1,
            rx_key: key_b_to_a_v1,
        })
        .unwrap();
    edge_b
        .try_add_remote_region_peer(RemoteRegionPeer {
            region_id: region_a,
            peer_edge_addr: edge_a.inter_region_addr(),
            key_id: 1,
            tx_key: key_b_to_a_v1,
            rx_key: key_a_to_b_v1,
        })
        .unwrap();
    edge_b.register_remote_public_ip(IpAddr::V4(region_a_ip), region_a);

    // Blackout Region A at epoch 10 on Region B -> retires (key_id = 1, key_a_to_b_v1).
    edge_b
        .apply_region_status(RegionStatusEvent {
            region_id: region_a,
            state: RegionState::Blackout,
            epoch: 10,
            updated_at_unix_ms: 10_000,
        })
        .unwrap();

    // Recover at strictly higher epoch 11: Blackout(10) -> Recovering(11) -> Healthy(11).
    assert_eq!(
        edge_b
            .apply_region_status(RegionStatusEvent {
                region_id: region_a,
                state: RegionState::Recovering,
                epoch: 11,
                updated_at_unix_ms: 11_000,
            })
            .unwrap(),
        BlackoutAction::Recovered {
            region_id: region_a,
            state: RegionState::Recovering,
            epoch: 11,
        }
    );
    assert_eq!(
        edge_b
            .apply_region_status(RegionStatusEvent {
                region_id: region_a,
                state: RegionState::Healthy,
                epoch: 11,
                updated_at_unix_ms: 11_500,
            })
            .unwrap(),
        BlackoutAction::Updated {
            region_id: region_a,
            state: RegionState::Healthy,
            epoch: 11,
        }
    );
    assert!(!edge_b.is_region_blacked_out(region_a));

    // Pitfall #11: re-registering the retired pre-blackout (key_id=1, key_a_to_b_v1) MUST fail!
    assert_eq!(
        edge_b
            .try_add_remote_region_peer(RemoteRegionPeer {
                region_id: region_a,
                peer_edge_addr: edge_a.inter_region_addr(),
                key_id: 1,
                tx_key: key_b_to_a_v1,
                rx_key: key_a_to_b_v1,
            })
            .unwrap_err(),
        PeerRegistrationError::RetiredKeyReused {
            region_id: region_a,
            key_id: 1,
        }
    );

    // Register fresh (key_id = 2) relay keys on both Region A and Region B!
    edge_a
        .try_add_remote_region_peer(RemoteRegionPeer {
            region_id: region_b,
            peer_edge_addr: edge_b.inter_region_addr(),
            key_id: 2,
            tx_key: key_a_to_b_v2,
            rx_key: key_b_to_a_v2,
        })
        .expect("rotate edge_a to fresh key_id=2");
    edge_b
        .try_add_remote_region_peer(RemoteRegionPeer {
            region_id: region_a,
            peer_edge_addr: edge_a.inter_region_addr(),
            key_id: 2,
            tx_key: key_b_to_a_v2,
            rx_key: key_a_to_b_v2,
        })
        .expect("register fresh key_id=2 on edge_b after recovery");

    // Late pre-blackout packet sealed under retired key_id=1 MUST STILL be permanently fenced!
    let stale_sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    let stale_inner = build_ipv4_udp_packet(server_ip, region_a_ip, 4444, 1024, b"pre-blackout");
    let stale_hdr = TunnelHeader::data(
        job_id,
        network_id,
        PlacementEpoch(1),
        region_a,
        region_b,
        TunnelFlags::HAIRPIN_RETURN,
        0,
    );
    let stale_frame = seal_hairpin_frame(
        &stale_hdr,
        &derive_relay_subkey(&key_a_to_b_v1, region_a, region_b, 1, &[0x12; 16]),
        RelayEnvelopePrefix {
            key_id: 1,
            sender: [0x12; 16],
            seq: 1,
        },
        &stale_inner,
    )
    .unwrap();
    stale_sender
        .send_to(&stale_frame, edge_b.inter_region_addr())
        .unwrap();

    let fence_deadline = Instant::now() + Duration::from_secs(2);
    while edge_b.blackout_counters().blackout_fenced_packets == 0 {
        assert!(Instant::now() < fence_deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(edge_b.metrics().blackout_fenced_packets, 1);

    // Fresh-epoch cross-region TCP traffic using key_id=2 succeeds cleanly!
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(rvisor_worker_switch::MockUpstreamResolver::new());
    let clock = Arc::new(ManualClock::new(30_000));
    let sw_b = spawn_switch(
        30,
        region_b,
        edge_b.tunnel_addr(),
        Arc::clone(&locations),
        Arc::clone(&aliases),
        Arc::clone(&upstream),
        Arc::clone(&clock),
        r_b_intra_key,
    );

    let (port_b, warden_nic_b) = SharedMemNicPort::pair().unwrap();
    let port_b = Arc::new(port_b);
    sw_b.register_sandbox(SandboxRegistration {
        job_id,
        tenant_id,
        network_id,
        epoch: PlacementEpoch(3),
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![SwitchEgressBlock {
            public_ipv4: region_a_ip,
            port_base: 1024,
            port_len: 64,
            // Route intra-region to local Edge B; Edge B hairpins `region_a_ip` to Edge A.
            region_id: region_b,
        }],
        dedicated_ingress_ips: vec![],
        egress_policy: EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(192, 0, 2, 0), 24)]),
        rate_limits: RateLimits::UNLIMITED,
        nic: Arc::clone(&port_b) as Arc<dyn NicPort>,
        imported_state: None,
    })
    .unwrap();

    let loc_b = SandboxLocation {
        job_id,
        worker_id: 30,
        worker_addr: sw_b.local_tunnel_addr(),
        epoch: PlacementEpoch(3),
        network_id,
        region_id: region_b,
    };
    dir_a.set_location(job_id, LookupResult::Found(loc_b.clone()));
    dir_b.set_location(job_id, LookupResult::Found(loc_b));

    let tcp_cfg = TcpConfig::default();
    let ident = SandboxNetworkIdentity::new_default(to_net_job_id(job_id));
    let stack = NetStack::new(ident, 4, tcp_cfg);
    stack.add_egress_block(EgressPortBlock::new(region_a, region_a_ip, 1024, 64));
    let mut node_b = WardenNetNode::new(stack, warden_nic_b, 1_000_000);

    let mut peer = MultiRegionInternetPeer::new(server_ip, internet_sock, tcp_cfg);
    peer.set_route(region_a_ip, edge_a.internet_addr());
    peer.set_route(region_b_ip, edge_b.internet_addr());

    let listen_sock = peer.stack.tcp_socket(AF_INET).unwrap();
    peer.stack
        .tcp_bind(listen_sock, net_v4(server_ip, server_port))
        .unwrap();
    peer.stack.tcp_listen(listen_sock, 16).unwrap();

    let guest_sock = node_b.stack.tcp_socket(AF_INET).unwrap();
    node_b
        .stack
        .tcp_connect(guest_sock, net_v4(server_ip, server_port), node_b.now_us)
        .unwrap();

    let mut peer_sock = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while peer_sock.is_none() || node_b.stack.tcp_state(guest_sock) != Some(TcpState::Established) {
        pump_network_once(&mut [&mut node_b], &[&sw_b], &mut peer);
        if peer_sock.is_none()
            && let Ok((accepted, _)) = peer.stack.tcp_accept(listen_sock)
        {
            peer_sock = Some(accepted);
        }
        assert!(
            Instant::now() < deadline,
            "recovered TCP handshake timed out"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let peer_sock = peer_sock.unwrap();

    let mut peer_rx = Vec::new();
    let mut guest_rx = Vec::new();
    tcp_send_all_from_guest(
        &mut node_b,
        guest_sock,
        b"recovered-epoch11-fresh-key-outbound",
        &[&sw_b],
        &mut peer,
        peer_sock,
        &mut peer_rx,
    );
    assert_eq!(peer_rx, b"recovered-epoch11-fresh-key-outbound");

    tcp_send_all_from_peer(
        &mut node_b,
        guest_sock,
        b"recovered-epoch11-fresh-key-inbound",
        &[&sw_b],
        &mut peer,
        peer_sock,
        &mut guest_rx,
    );
    assert_eq!(guest_rx, b"recovered-epoch11-fresh-key-inbound");
}

// ============================================================================
// Test 4: 80-bit JobId Bijective (region_id, local_shard) IPv6 & Wire Contract
// ============================================================================

#[test]
fn m11_job_id_80bit_regional_ipv6_bijection_and_status_wire_parsing() {
    // Prefix constants match `rvisor-kernel-net` bit-for-bit.
    assert_eq!(DEFAULT_DATA_PREFIX_48, DEFAULT_PRIVATE_PREFIX.octets());
    assert_eq!(DEFAULT_CONTROL_PREFIX_48, DEFAULT_CONTROL_PREFIX.octets());

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 2,
            job_id_region_partition: JobIdRegionPartition::DEFAULT,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir,
    );

    // Default 8/8 split: verify EdgeRouter O(1) home-region hint matches `rvisor-kernel-net`.
    for &(region_id, local_shard, seq) in &[
        (0u16, 0u16, 0u64),
        (1, 7, 42),
        (17, 200, 0x0123_4567_89ab_cdef),
        (255, 255, u64::MAX),
    ] {
        let job_id = JobIdRegionPartition::DEFAULT
            .encode_job_id(region_id, local_shard, seq)
            .expect("encode 80-bit JobId");
        assert_eq!(job_id.to_le_bytes().len(), 10);

        let data_v6 = derive_data_ipv6(job_id);
        let ctrl_v6 = derive_control_ipv6(DEFAULT_CONTROL_PREFIX_48, job_id);

        // Must match `rvisor-kernel-net` derivation identically.
        assert_eq!(
            data_v6,
            DEFAULT_PRIVATE_PREFIX.derive_ipv6(to_net_job_id(job_id))
        );
        assert_eq!(
            ctrl_v6,
            DEFAULT_CONTROL_PREFIX.derive_ipv6(to_net_job_id(job_id))
        );

        // Round-trip both prefixes losslessly.
        assert_eq!(extract_job_id_from_data_ipv6(data_v6), Some(job_id));
        assert_eq!(
            extract_job_id_from_ipv6(DEFAULT_CONTROL_PREFIX_48, ctrl_v6),
            Some(job_id)
        );
        assert_eq!(
            JobIdRegionPartition::DEFAULT.decode_job_id(job_id),
            (region_id, local_shard, seq)
        );

        // Zero-allocation O(1) home-region hint on EdgeRouter.
        assert_eq!(router.home_region_hint_for_ipv6(data_v6), Some(region_id));
        assert_eq!(router.home_region_hint_for_ipv6(ctrl_v6), Some(region_id));
        assert_eq!(router.home_region_hint_for_job(job_id), region_id);
        assert_eq!(
            extract_home_region_default_prefixes(JobIdRegionPartition::DEFAULT, data_v6),
            Some(region_id)
        );
    }

    // Non-rvisor IPv6 returns None.
    let external_v6: Ipv6Addr = "2001:db8::1".parse().unwrap();
    assert_eq!(router.home_region_hint_for_ipv6(external_v6), None);

    // Arbitrary bit splits 1..=15 all round-trip bijectively across data + control prefixes.
    for bits in 1u8..=15 {
        let part = JobIdRegionPartition::new(bits).unwrap();
        let r = part.max_region_id();
        let s = part.max_local_shard();
        let seq = 0xfeed_face_cafe_babe;
        let job_id = part.encode_job_id(r, s, seq).unwrap();
        let d_v6 = derive_data_ipv6(job_id);
        let c_v6 = derive_control_ipv6(DEFAULT_CONTROL_PREFIX_48, job_id);
        assert_eq!(extract_home_region_default_prefixes(part, d_v6), Some(r));
        assert_eq!(extract_home_region_default_prefixes(part, c_v6), Some(r));
        assert_eq!(
            part.decode_job_id(extract_job_id_from_data_ipv6(d_v6).unwrap()),
            (r, s, seq)
        );
        assert_eq!(
            part.decode_job_id(extract_job_id_from_ipv6(DEFAULT_CONTROL_PREFIX_48, c_v6).unwrap()),
            (r, s, seq)
        );
    }

    // Wire JSON contract round-trip (`GET /v1/internal/regions/status` & `EventHub`).
    let payload = br#"{"regions":[{"region_id":1,"state":"blackout","epoch":10,"updated_at_unix_ms":1700000010000},{"region_id":2,"state":"healthy","epoch":10,"updated_at_unix_ms":1700000010000}]}"#;
    let parsed = parse_region_status_list_json(payload).expect("parse regions/status JSON");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].region_id, 1);
    assert_eq!(parsed[0].state, RegionState::Blackout);
    assert_eq!(parsed[0].epoch, 10);
    assert_eq!(parsed[1].region_id, 2);
    assert_eq!(parsed[1].state, RegionState::Healthy);
    assert_eq!(
        RegionStatusEvent::from_json_str(&parsed[0].to_json()).unwrap(),
        parsed[0]
    );
}
