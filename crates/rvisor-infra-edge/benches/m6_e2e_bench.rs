#![forbid(unsafe_code)]

//! Wave 3B: Full 3-Crate M6 End-to-End Dataplane Microbenchmark
//! (`rvisor-kernel-net` <-> `rvisor-worker-switch` (`rvisor-ring`) <-> `rvisor-infra-edge`).
//!
//! Run in release mode:
//! ```sh
//! cargo bench -p rvisor-infra-edge --bench m6_e2e_bench
//! ```

use std::collections::{HashSet, VecDeque};
use std::hint::black_box;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr as StdSocketAddr, UdpSocket};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::port_blocks::{
    AllocatorPortBlockLookup, PoolConfig, PoolId, PortBlockAllocator,
};
use rvisor_infra_edge::router::{
    EdgeRouter, EdgeRouterConfig, EdgeUdpNode, FastRouteOutcome, InMemoryDirectory, LookupResult,
    SandboxLocation,
};
use rvisor_infra_edge::tunnel::decode_intra_region_frame;
use rvisor_kernel_net::abi::{AF_INET, AF_INET6, IPPROTO_TCP, SandboxEpoch};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_PRIVATE_PREFIX, JobId as NetJobId, SandboxId,
    SandboxNetworkIdentity,
};
use rvisor_kernel_net::nat::EgressPortBlock;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::tls::{
    SecretBuf, SerializableTls13State, SnapshotKind, Tls13CipherSuite, Tls13RecordLayer,
    TlsConnTable,
};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{
    CapturedFrame, ChecksumMode, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_GSO, NIC_FLAG_RX_CSUM,
    NicFrameMeta as NetNicMeta, VecTxSink,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::NicFrameMeta as RingNicMeta;
use rvisor_worker_switch::{
    AliasDirectory, CaptureEgressSink, EgressBlock, EgressPolicy, InMemoryAliasDirectory,
    InMemoryLocationDirectory, IpCidr, LocationEntry, LocationLookup, ManualClock, MeshSet,
    MockUpstreamResolver, MonotonicClock, NicFrame, NicFrameFlags, NicPort, RateLimits,
    SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig, UdpTunnelTransport,
    UpstreamResolver, WardenShmNicHandle, build_ipv4_tcp_packet, tcp_flags,
};

const LINUX_EAGAIN: i32 = 11;
const LINUX_TCP_NODELAY: i32 = 1;

#[inline]
const fn to_net_job_id(id: JobId) -> NetJobId {
    NetJobId::new(id.shard, id.sequence)
}

#[inline]
fn percentile_us(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[inline]
fn mean_us(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.iter().sum::<f64>() / (vals.len() as f64)
}

struct BenchWardenNode {
    stack: NetStack,
    warden_nic: WardenShmNicHandle,
    pending_tx: VecDeque<CapturedFrame>,
    rx_scratch: Vec<u8>,
    now_us: u64,
    gso_frames_tx: u64,
    gro_frames_rx: u64,
}

impl BenchWardenNode {
    fn new(stack: NetStack, warden_nic: WardenShmNicHandle) -> Self {
        Self {
            stack,
            warden_nic,
            pending_tx: VecDeque::new(),
            rx_scratch: Vec::with_capacity(65_824),
            now_us: 1_000_000,
            gso_frames_tx: 0,
            gro_frames_rx: 0,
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
            let meta =
                RingNicMeta::new(frame.meta.flags, frame.meta.gso_mss, frame.meta.payload_len);
            match self.warden_nic.tx_send_meta(meta, &frame.bytes) {
                Ok(_) => {
                    if frame.meta.has_flag(NIC_FLAG_GSO) {
                        self.gso_frames_tx += 1;
                    }
                    sent += 1;
                }
                Err(e) if e.is_would_block() => {
                    self.pending_tx.push_front(frame);
                    break;
                }
                Err(e) => panic!("tx_send_meta failed: {e}"),
            }
        }
        sent
    }

    fn pump_rx(&mut self, max_frames: usize) -> usize {
        let mut count = 0usize;
        for _ in 0..max_frames {
            match self.warden_nic.try_recv_into(&mut self.rx_scratch) {
                Ok(hdr) => {
                    count += 1;
                    if hdr.flags.contains(NicFrameFlags::GRO_COALESCED) {
                        self.gro_frames_rx += 1;
                    }
                    let mut flags = 0u16;
                    if hdr.flags.contains(NicFrameFlags::CSUM_RX_VERIFIED) {
                        flags |= NIC_FLAG_RX_CSUM;
                    }
                    if hdr.flags.contains(NicFrameFlags::DEDICATED_INGRESS) {
                        flags |= NIC_FLAG_DEDICATED_INGRESS;
                    }
                    let meta = NetNicMeta::new(flags, 0, self.rx_scratch.len() as u32);
                    let batch = [(meta, self.rx_scratch.as_slice())];
                    let _ = self.stack.process_rx_batch(&batch, self.now_us);
                }
                Err(e) if e.is_would_block() => break,
                Err(e) => panic!("try_recv_into failed: {e}"),
            }
        }
        if count > 0 {
            self.stack
                .set_rx_consumer_idx(self.warden_nic.rx_consumer_idx());
        }
        count
    }
}

fn spawn_switch(
    worker_id: u64,
    region_id: u16,
    intra_key: Option<[u8; 32]>,
    edge_addr: Option<StdSocketAddr>,
    locations: Arc<InMemoryLocationDirectory>,
    clock: Arc<ManualClock>,
    egress_sink: Option<Arc<dyn rvisor_worker_switch::EgressSink>>,
) -> Switch {
    let mut cfg = SwitchConfig::new(worker_id, region_id, [0x5Au8; 32], [0xC3u8; 32]);
    cfg.tunnel_crypto.intra_region_key = intra_key;
    if let Some(edge) = edge_addr {
        cfg.edge_addrs.insert(region_id, edge);
        cfg.default_edge_addr = Some(edge);
        cfg.authenticated_edges.insert(edge);
    }
    let transport = Arc::new(
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind switch udp"),
    );
    Switch::new(
        cfg,
        transport,
        locations as Arc<dyn LocationLookup>,
        Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
        Arc::new(MockUpstreamResolver::new()) as Arc<dyn UpstreamResolver>,
        clock as Arc<dyn MonotonicClock>,
        egress_sink,
    )
    .expect("spawn switch")
}

#[allow(clippy::too_many_arguments)]
fn attach_node(
    sw: &Switch,
    locations: &InMemoryLocationDirectory,
    job_id: JobId,
    network_id: u64,
    egress_blocks: Vec<EgressBlock>,
    egress_policy: EgressPolicy,
    tcp_cfg: TcpConfig,
) -> (Ipv6Addr, Arc<SharedMemNicPort>, BenchWardenNode) {
    let (port, warden_nic) = SharedMemNicPort::pair().expect("shm nic pair");
    let port = Arc::new(port);
    let ipv6 = sw
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id: 1,
            network_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks,
            dedicated_ingress_ips: vec![],
            egress_policy,
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .expect("register sandbox");
    locations.upsert(LocationEntry {
        job_id,
        worker_id: sw.worker_id(),
        worker_addr: sw.local_tunnel_addr(),
        region_id: sw.region_id(),
        epoch: PlacementEpoch(1),
        tenant_id: 1,
        environment_id: 0,
        network_id,
        mesh_ids: MeshSet::EMPTY,
    });
    let stack = NetStack::new(
        SandboxNetworkIdentity::new_default(to_net_job_id(job_id)),
        4,
        tcp_cfg,
    );
    (ipv6, port, BenchWardenNode::new(stack, warden_nic))
}

fn establish_v6_pair(
    node_a: &mut BenchWardenNode,
    node_b: &mut BenchWardenNode,
    ipv6_b: Ipv6Addr,
    switches: &[&Switch],
) -> (TcpSocketId, TcpSocketId) {
    let listen = node_b.stack.tcp_socket(AF_INET6).unwrap();
    node_b
        .stack
        .tcp_bind(listen, NetSocketAddr::new(IpAddrBytes::UNSPEC_V6, 8080))
        .unwrap();
    node_b.stack.tcp_listen(listen, 16).unwrap();

    let cli = node_a.stack.tcp_socket(AF_INET6).unwrap();
    node_a
        .stack
        .tcp_connect(cli, NetSocketAddr::v6(ipv6_b.octets(), 8080), node_a.now_us)
        .unwrap();

    let mut srv = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        node_a.pump_tx();
        node_b.pump_tx();
        for sw in switches {
            sw.poll_once();
        }
        node_a.pump_rx(64);
        node_b.pump_rx(64);
        if srv.is_none()
            && let Ok((s, _)) = node_b.stack.tcp_accept(listen)
        {
            srv = Some(s);
        }
        if let Some(s) = srv
            && node_a.stack.tcp_state(cli) == Some(TcpState::Established)
        {
            return (cli, s);
        }
        assert!(
            Instant::now() < deadline,
            "timed out establishing v6 TCP pair"
        );
        thread::yield_now();
    }
}

// ============================================================================
// Benchmark 1: Sandbox-to-Sandbox TCP Bulk Transfer (Same-Worker GSO vs Cross-Worker Tunnel)
// ============================================================================

fn run_bulk_transfer(
    label: &str,
    same_worker: bool,
    intra_key: Option<[u8; 32]>,
    checksum: ChecksumMode,
    total_bytes: usize,
) {
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let sw1 = spawn_switch(
        1,
        1,
        intra_key,
        None,
        Arc::clone(&locations),
        Arc::clone(&clock),
        None,
    );
    let sw2 = if same_worker {
        None
    } else {
        Some(spawn_switch(
            2,
            1,
            intra_key,
            None,
            Arc::clone(&locations),
            Arc::clone(&clock),
            None,
        ))
    };

    let tcp_cfg = TcpConfig {
        gso_enabled: true,
        checksum,
        default_rcvbuf: 256 * 1024,
        default_sndbuf: 256 * 1024,
        max_rcvbuf: 256 * 1024,
        max_sndbuf: 256 * 1024,
        enable_delayed_ack: false,
        enable_rcv_autotuning: false,
        ..Default::default()
    };

    let (_v6_a, _pa, mut node_a) = attach_node(
        &sw1,
        &locations,
        JobId::new(1, 101),
        100,
        vec![],
        EgressPolicy::deny_all(),
        tcp_cfg,
    );
    let sw_b = sw2.as_ref().unwrap_or(&sw1);
    let (v6_b, _pb, mut node_b) = attach_node(
        sw_b,
        &locations,
        JobId::new(1, 102),
        100,
        vec![],
        EgressPolicy::deny_all(),
        tcp_cfg,
    );

    let switches: Vec<&Switch> = match &sw2 {
        Some(s2) => vec![&sw1, s2],
        None => vec![&sw1],
    };
    let (cli, srv) = establish_v6_pair(&mut node_a, &mut node_b, v6_b, &switches);

    let chunk = vec![0x5Au8; 65_536];
    let mut recv_buf = vec![0u8; 65_536];

    // Warmup 1 MiB to open congestion window cleanly.
    let warmup_bytes = 1024 * 1024usize;
    let (mut w_sent, mut w_recv) = (0usize, 0usize);
    while w_recv < warmup_bytes {
        if w_sent < warmup_bytes {
            let rem = (warmup_bytes - w_sent).min(chunk.len());
            if let Ok((n, _)) = node_a.stack.tcp_send(cli, &chunk[..rem], node_a.now_us) {
                w_sent += n;
            }
        }
        let mut work = node_a.pump_tx() + node_b.pump_tx();
        for sw in &switches {
            work += sw.poll_once();
        }
        work += node_a.pump_rx(64) + node_b.pump_rx(64);
        while let Ok((n, _)) = node_b
            .stack
            .tcp_recv(srv, &mut recv_buf, false, node_b.now_us)
        {
            if n == 0 {
                break;
            }
            w_recv += n;
        }
        if work == 0 {
            node_a.now_us += 10_000;
            node_b.now_us += 10_000;
            let _ = node_a.stack.poll_timers(node_a.now_us);
            let _ = node_b.stack.poll_timers(node_b.now_us);
        }
    }

    let gso_before = node_a.gso_frames_tx;
    let gro_before = node_b.gro_frames_rx;
    let seg_before = sw1.stats().gso_segments_emitted;

    let t0 = Instant::now();
    let (mut sent, mut recvd) = (0usize, 0usize);
    while recvd < total_bytes {
        while sent < total_bytes {
            let rem = (total_bytes - sent).min(chunk.len());
            match node_a.stack.tcp_send(cli, &chunk[..rem], node_a.now_us) {
                Ok((n, _)) if n > 0 => sent += n,
                _ => break,
            }
        }
        let mut work = node_a.pump_tx() + node_b.pump_tx();
        for sw in &switches {
            work += sw.poll_once();
        }
        work += node_a.pump_rx(64) + node_b.pump_rx(64);
        while let Ok((n, _)) = node_b
            .stack
            .tcp_recv(srv, &mut recv_buf, false, node_b.now_us)
        {
            if n == 0 {
                break;
            }
            recvd += n;
            black_box(recv_buf[0]);
        }
        if work == 0 {
            node_a.now_us += 1_000;
            node_b.now_us += 1_000;
            let _ = node_a.stack.poll_timers(node_a.now_us);
            let _ = node_b.stack.poll_timers(node_b.now_us);
        }
    }
    let elapsed = t0.elapsed();
    assert_eq!(recvd, total_bytes);

    let gbps = ((total_bytes as f64) * 8.0) / elapsed.as_secs_f64().max(1e-9) / 1e9;
    let gso_frames = node_a.gso_frames_tx - gso_before;
    let gro_frames = node_b.gro_frames_rx - gro_before;
    let gso_segs = sw1.stats().gso_segments_emitted - seg_before;
    println!(
        "  {label:<44} | {gbps:7.2} Gbps | {:7.2} ms | gso={gso_frames:5} segs={gso_segs:6} gro={gro_frames:5}",
        elapsed.as_secs_f64() * 1e3
    );
}

fn bench_sandbox_to_sandbox_bulk() {
    println!(
        "\n=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ==="
    );
    run_bulk_transfer(
        "Same-worker 64 KiB GSO (Offloaded csum, 32 MiB)",
        true,
        None,
        ChecksumMode::Offloaded,
        32 * 1024 * 1024,
    );
    run_bulk_transfer(
        "Same-worker 64 KiB GSO (Software csum,  32 MiB)",
        true,
        None,
        ChecksumMode::Software,
        32 * 1024 * 1024,
    );
    run_bulk_transfer(
        "Cross-worker UDP RVTN v2 plain          (8 MiB)",
        false,
        None,
        ChecksumMode::Software,
        8 * 1024 * 1024,
    );
    run_bulk_transfer(
        "Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB)",
        false,
        Some([0x7Au8; 32]),
        ChecksumMode::Software,
        8 * 1024 * 1024,
    );
}

// ============================================================================
// Benchmark 2: End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT
// ============================================================================

fn bench_nat_switch_edge_rtt_sync(warmup: usize, rounds: usize) {
    let region_id = 1u16;
    let shared_ip = Ipv4Addr::new(198, 51, 100, 10);
    let peer_ip = Ipv4Addr::new(203, 0, 113, 50);
    let job_a = JobId::new(1, 201);
    let network_id = 200u64;

    let pool_cfg = PoolConfig::default();
    let allocator = Arc::new(RwLock::new(PortBlockAllocator::new(pool_cfg).unwrap()));
    let grant = {
        let mut alloc = allocator.write().unwrap();
        alloc
            .register_address(PoolId::Shared, shared_ip, region_id)
            .unwrap();
        alloc.allocate_block(PoolId::Shared, job_a, 1_000).unwrap()
    };

    let egress_capture = Arc::new(CaptureEgressSink::new());
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let sw1 = spawn_switch(
        1,
        region_id,
        None,
        None,
        Arc::clone(&locations),
        Arc::clone(&clock),
        Some(Arc::clone(&egress_capture) as Arc<dyn rvisor_worker_switch::EgressSink>),
    );

    let (_v6, port_a, mut node_a) = attach_node(
        &sw1,
        &locations,
        job_a,
        network_id,
        vec![EgressBlock {
            region_id,
            public_ipv4: shared_ip,
            port_base: grant.first_port(),
            port_len: grant.port_count,
        }],
        EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24)]),
        TcpConfig {
            enable_delayed_ack: false,
            ..Default::default()
        },
    );
    node_a
        .stack
        .add_egress_block(EgressPortBlock::from_placement_u64(
            grant.to_placement_u64(),
            region_id,
            pool_cfg.port_start,
        ));

    // Real stateless EdgeRouter (in-process synchronous routing via route_internet_packet_fast)
    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    edge_dir.set_location(
        job_a,
        LookupResult::Found(SandboxLocation {
            job_id: job_a,
            worker_id: 1,
            worker_addr: sw1.local_tunnel_addr(),
            epoch: PlacementEpoch(1),
            network_id,
            region_id,
        }),
    );
    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let mut edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            shared_egress_ips: shared_ips,
            ..EdgeRouterConfig::default()
        },
        edge_dir.clone(),
        Arc::new(AllocatorPortBlockLookup(Arc::clone(&allocator))),
        edge_dir,
    );

    // Real external peer NetStack
    let peer_ident = SandboxNetworkIdentity::new(
        SandboxId::new(99, 1),
        DEFAULT_PRIVATE_PREFIX,
        DEFAULT_CONTROL_PREFIX,
        peer_ip,
        SandboxEpoch::INITIAL,
    );
    let peer_stack = NetStack::new(
        peer_ident,
        4,
        TcpConfig {
            enable_delayed_ack: false,
            ..Default::default()
        },
    );

    let peer_listen = peer_stack.tcp_socket(AF_INET).unwrap();
    peer_stack
        .tcp_bind(peer_listen, NetSocketAddr::new(IpAddrBytes::UNSPEC_V4, 443))
        .unwrap();
    peer_stack.tcp_listen(peer_listen, 16).unwrap();

    let cli = node_a.stack.tcp_socket(AF_INET).unwrap();
    let one = 1i32.to_ne_bytes();
    node_a
        .stack
        .tcp_setsockopt(cli, IPPROTO_TCP, LINUX_TCP_NODELAY, &one, node_a.now_us)
        .unwrap();
    node_a
        .stack
        .tcp_connect(
            cli,
            NetSocketAddr::new(IpAddrBytes::from_v4(peer_ip), 443),
            node_a.now_us,
        )
        .unwrap();

    let mut edge_scratch = Vec::with_capacity(2048);
    let now_inst = Instant::now();
    let mut peer_conn = None;

    let pump_sync = |node_a: &mut BenchWardenNode,
                     peer_stack: &NetStack,
                     edge_router: &mut EdgeRouter,
                     edge_scratch: &mut Vec<u8>| {
        node_a.pump_tx();
        sw1.poll_sandbox_tx();
        let out_pkts = egress_capture.take_all();
        if !out_pkts.is_empty() {
            let refs: Vec<(NetNicMeta, &[u8])> = out_pkts
                .iter()
                .map(|p| {
                    (
                        NetNicMeta::new(0, 0, p.payload.len() as u32),
                        p.payload.as_slice(),
                    )
                })
                .collect();
            let _ = peer_stack.process_rx_batch(&refs, node_a.now_us);
        }
        let mut peer_tx = VecTxSink::new();
        let _ = peer_stack.drain_tx_batch(&mut peer_tx, node_a.now_us);
        for frame in peer_tx.frames {
            let outcome =
                edge_router.route_internet_packet_fast(&frame.bytes, now_inst, edge_scratch);
            assert!(matches!(outcome, FastRouteOutcome::ForwardToWorker { .. }));
            let (_hdr, inner_ip) = decode_intra_region_frame(edge_scratch, None).unwrap();
            let _ = port_a.rx_enqueue(NicFrame::new_ip(inner_ip.to_vec()));
        }
        node_a.pump_rx(64);
    };

    while peer_conn.is_none() || node_a.stack.tcp_state(cli) != Some(TcpState::Established) {
        pump_sync(
            &mut node_a,
            &peer_stack,
            &mut edge_router,
            &mut edge_scratch,
        );
        if peer_conn.is_none()
            && let Ok((s, _)) = peer_stack.tcp_accept(peer_listen)
        {
            peer_stack
                .tcp_setsockopt(s, IPPROTO_TCP, LINUX_TCP_NODELAY, &one, node_a.now_us)
                .unwrap();
            peer_conn = Some(s);
        }
    }
    let peer_conn = peer_conn.unwrap();

    let ping = [0xA5u8; 64];
    let mut peer_buf = [0u8; 128];
    let mut cli_buf = [0u8; 128];
    let mut samples_us = Vec::with_capacity(rounds);

    for i in 0..(warmup + rounds) {
        let t0 = Instant::now();
        node_a.stack.tcp_send(cli, &ping, node_a.now_us).unwrap();
        // Forward to peer
        loop {
            pump_sync(
                &mut node_a,
                &peer_stack,
                &mut edge_router,
                &mut edge_scratch,
            );
            match peer_stack.tcp_recv(peer_conn, &mut peer_buf, false, node_a.now_us) {
                Ok((64, _)) => break,
                Err(e) if e.0 == LINUX_EAGAIN => continue,
                other => panic!("unexpected peer recv: {other:?}"),
            }
        }
        // Peer echoes back through EdgeRouter -> SharedMemNicPort -> NetStack reverse-NAT
        peer_stack
            .tcp_send(peer_conn, &peer_buf[..64], node_a.now_us)
            .unwrap();
        loop {
            pump_sync(
                &mut node_a,
                &peer_stack,
                &mut edge_router,
                &mut edge_scratch,
            );
            match node_a
                .stack
                .tcp_recv(cli, &mut cli_buf, false, node_a.now_us)
            {
                Ok((64, _)) => break,
                Err(e) if e.0 == LINUX_EAGAIN => continue,
                other => panic!("unexpected cli recv: {other:?}"),
            }
        }
        let dt_us = t0.elapsed().as_nanos() as f64 / 1_000.0;
        black_box(cli_buf[0]);
        if i >= warmup {
            samples_us.push(dt_us);
        }
    }

    samples_us.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  {:<44} | n={rounds:4} | p50={:7.2} us | p99={:7.2} us | mean={:7.2} us",
        "In-proc 3-crate (NAT + ShmNic + Switch + Edge)",
        percentile_us(&samples_us, 0.50),
        percentile_us(&samples_us, 0.99),
        mean_us(&samples_us),
    );
}

fn bench_nat_switch_edge_rtt_live_udp(warmup: usize, rounds: usize) {
    let intra_key = Some([0x7Au8; 32]);
    let region_id = 1u16;
    let shared_ip = Ipv4Addr::new(198, 51, 100, 11);
    let peer_ip = Ipv4Addr::new(203, 0, 113, 51);
    let job_a = JobId::new(1, 202);
    let network_id = 201u64;

    let pool_cfg = PoolConfig::default();
    let allocator = Arc::new(RwLock::new(PortBlockAllocator::new(pool_cfg).unwrap()));
    let grant = {
        let mut alloc = allocator.write().unwrap();
        alloc
            .register_address(PoolId::Shared, shared_ip, region_id)
            .unwrap();
        alloc.allocate_block(PoolId::Shared, job_a, 1_000).unwrap()
    };

    let peer_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let peer_udp_addr = peer_udp.local_addr().unwrap();
    peer_udp.set_nonblocking(true).unwrap();

    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            shared_egress_ips: shared_ips,
            intra_region_key: intra_key,
            ..EdgeRouterConfig::default()
        },
        edge_dir.clone(),
        Arc::new(AllocatorPortBlockLookup(Arc::clone(&allocator))),
        edge_dir.clone(),
    );
    let edge = EdgeUdpNode::spawn(
        edge_router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(peer_udp_addr),
    )
    .expect("spawn EdgeUdpNode");

    let locations = Arc::new(InMemoryLocationDirectory::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let sw1 = spawn_switch(
        1,
        region_id,
        intra_key,
        Some(edge.tunnel_addr()),
        Arc::clone(&locations),
        Arc::clone(&clock),
        None,
    );

    let (_v6, _pa, mut node_a) = attach_node(
        &sw1,
        &locations,
        job_a,
        network_id,
        vec![EgressBlock {
            region_id,
            public_ipv4: shared_ip,
            port_base: grant.first_port(),
            port_len: grant.port_count,
        }],
        EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24)]),
        TcpConfig {
            enable_delayed_ack: false,
            ..Default::default()
        },
    );
    node_a
        .stack
        .add_egress_block(EgressPortBlock::from_placement_u64(
            grant.to_placement_u64(),
            region_id,
            pool_cfg.port_start,
        ));
    edge_dir.set_location(
        job_a,
        LookupResult::Found(SandboxLocation {
            job_id: job_a,
            worker_id: 1,
            worker_addr: sw1.local_tunnel_addr(),
            epoch: PlacementEpoch(1),
            network_id,
            region_id,
        }),
    );

    let peer_stack = NetStack::new(
        SandboxNetworkIdentity::new(
            SandboxId::new(99, 2),
            DEFAULT_PRIVATE_PREFIX,
            DEFAULT_CONTROL_PREFIX,
            peer_ip,
            SandboxEpoch::INITIAL,
        ),
        4,
        TcpConfig {
            enable_delayed_ack: false,
            ..Default::default()
        },
    );
    let peer_listen = peer_stack.tcp_socket(AF_INET).unwrap();
    peer_stack
        .tcp_bind(peer_listen, NetSocketAddr::new(IpAddrBytes::UNSPEC_V4, 443))
        .unwrap();
    peer_stack.tcp_listen(peer_listen, 16).unwrap();

    let one = 1i32.to_ne_bytes();
    let cli = node_a.stack.tcp_socket(AF_INET).unwrap();
    node_a
        .stack
        .tcp_setsockopt(cli, IPPROTO_TCP, LINUX_TCP_NODELAY, &one, node_a.now_us)
        .unwrap();
    node_a
        .stack
        .tcp_connect(
            cli,
            NetSocketAddr::new(IpAddrBytes::from_v4(peer_ip), 443),
            node_a.now_us,
        )
        .unwrap();

    let mut udp_tmp = [0u8; 4096];
    let edge_inet = edge.internet_addr();
    let pump_udp = |node_a: &mut BenchWardenNode, peer_stack: &NetStack, udp_tmp: &mut [u8]| {
        node_a.pump_tx();
        sw1.poll_once();
        while let Ok((n, _)) = peer_udp.recv_from(udp_tmp) {
            let batch = [(NetNicMeta::new(0, 0, n as u32), &udp_tmp[..n])];
            let _ = peer_stack.process_rx_batch(&batch, node_a.now_us);
        }
        let mut p_tx = VecTxSink::new();
        let _ = peer_stack.drain_tx_batch(&mut p_tx, node_a.now_us);
        for f in p_tx.frames {
            let _ = peer_udp.send_to(&f.bytes, edge_inet);
        }
        sw1.poll_once();
        node_a.pump_rx(64);
    };

    let mut peer_conn = None;
    while peer_conn.is_none() || node_a.stack.tcp_state(cli) != Some(TcpState::Established) {
        pump_udp(&mut node_a, &peer_stack, &mut udp_tmp);
        if peer_conn.is_none()
            && let Ok((s, _)) = peer_stack.tcp_accept(peer_listen)
        {
            peer_stack
                .tcp_setsockopt(s, IPPROTO_TCP, LINUX_TCP_NODELAY, &one, node_a.now_us)
                .unwrap();
            peer_conn = Some(s);
        }
        thread::yield_now();
    }
    let peer_conn = peer_conn.unwrap();

    let ping = [0x5Au8; 64];
    let mut peer_buf = [0u8; 128];
    let mut cli_buf = [0u8; 128];
    let mut samples_us = Vec::with_capacity(rounds);

    for i in 0..(warmup + rounds) {
        let t0 = Instant::now();
        node_a.stack.tcp_send(cli, &ping, node_a.now_us).unwrap();
        loop {
            pump_udp(&mut node_a, &peer_stack, &mut udp_tmp);
            match peer_stack.tcp_recv(peer_conn, &mut peer_buf, false, node_a.now_us) {
                Ok((64, _)) => break,
                Err(e) if e.0 == LINUX_EAGAIN => continue,
                other => panic!("unexpected peer recv: {other:?}"),
            }
        }
        peer_stack
            .tcp_send(peer_conn, &peer_buf[..64], node_a.now_us)
            .unwrap();
        loop {
            pump_udp(&mut node_a, &peer_stack, &mut udp_tmp);
            match node_a
                .stack
                .tcp_recv(cli, &mut cli_buf, false, node_a.now_us)
            {
                Ok((64, _)) => break,
                Err(e) if e.0 == LINUX_EAGAIN => continue,
                other => panic!("unexpected cli recv: {other:?}"),
            }
        }
        let dt_us = t0.elapsed().as_nanos() as f64 / 1_000.0;
        black_box(cli_buf[0]);
        if i >= warmup {
            samples_us.push(dt_us);
        }
    }

    samples_us.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  {:<44} | n={rounds:4} | p50={:7.2} us | p99={:7.2} us | mean={:7.2} us",
        "Live UDP RVTN v2 HMAC (EdgeUdpNode loopback)",
        percentile_us(&samples_us, 0.50),
        percentile_us(&samples_us, 0.99),
        mean_us(&samples_us),
    );
}

fn bench_nat_switch_edge_rtt() {
    println!("\n=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===");
    bench_nat_switch_edge_rtt_sync(100, 2_000);
    bench_nat_switch_edge_rtt_live_udp(50, 500);
}

// ============================================================================
// Benchmark 3: End-to-End Live Migration Cutover Pause
//              (NetStack snapshot + Tls13 snapshot + SharedMemNicPort drain + restore)
// ============================================================================

fn bench_live_migration_cutover(
    label: &str,
    tls_conns: usize,
    queued_rx_frames: usize,
    warmup: usize,
    iters: usize,
) {
    let tcp_cfg = TcpConfig::default();
    let stack = NetStack::new(
        SandboxNetworkIdentity::new_default(SandboxId::new(1, 301)),
        4,
        tcp_cfg,
    );
    stack.add_egress_block(EgressPortBlock::new(
        1,
        Ipv4Addr::new(198, 51, 100, 10),
        1024,
        64,
    ));

    // Populate a realistic listening socket + `tls_conns` active loopback TCP connections.
    let srv_listen = stack.tcp_socket(AF_INET).unwrap();
    stack
        .tcp_bind(srv_listen, NetSocketAddr::v4(127, 0, 0, 1, 8080))
        .unwrap();
    stack
        .tcp_listen(srv_listen, (tls_conns as u32).max(16))
        .unwrap();
    for _ in 0..tls_conns {
        let cli = stack.tcp_socket(AF_INET).unwrap();
        stack
            .tcp_connect(cli, NetSocketAddr::v4(127, 0, 0, 1, 8080), 1_000_000)
            .unwrap();
        let _ = stack.tcp_accept(srv_listen);
    }

    // Build real TLS 1.3 state (`Tls13RecordLayer` for 1 conn; `TlsConnTable` for N conns).
    let c_sec = SecretBuf::from_slice(&[0x11u8; 32]);
    let s_sec = SecretBuf::from_slice(&[0x22u8; 32]);
    let base_tls_state = SerializableTls13State::from_traffic_secrets(
        Tls13CipherSuite::Aes128GcmSha256,
        &c_sec,
        &s_sec,
        10,
        20,
    );
    let single_tls = Tls13RecordLayer::from_state_lazy(base_tls_state.clone()).unwrap();
    let mut tls_table = TlsConnTable::with_capacity(tls_conns.max(1));
    for _ in 0..tls_conns {
        tls_table
            .insert_state(base_tls_state.clone(), false)
            .unwrap();
    }

    // Pre-build realistic 1,500 B IPv4/TCP RX frame for queuing into `SharedMemNicPort`.
    let rx_pkt = build_ipv4_tcp_packet(
        Ipv4Addr::new(203, 0, 113, 50),
        Ipv4Addr::new(198, 51, 100, 10),
        443,
        1024,
        10_000,
        20_000,
        tcp_flags::ACK,
        65535,
        &[0x33u8; 1460],
    );
    let rx_frame = NicFrame::new_ip(rx_pkt);

    let mut total_us = Vec::with_capacity(iters);
    let mut snap_us = Vec::with_capacity(iters);
    let mut drain_us = Vec::with_capacity(iters);
    let mut restore_us = Vec::with_capacity(iters);

    for i in 0..(warmup + iters) {
        // Fresh SharedMemNicPort pair with `queued_rx_frames` unconsumed 1,500 B packets sitting in RX ring!
        let (port, mut warden) = SharedMemNicPort::pair().expect("shm nic pair");
        // Advance consumer cursor slightly to exercise non-zero byte offset drain.
        port.rx_enqueue(rx_frame.clone()).unwrap();
        let _ = warden.try_recv().unwrap();
        let consumer_idx = warden.rx_consumer_idx();
        stack.set_rx_consumer_idx(consumer_idx);

        for _ in 0..queued_rx_frames {
            port.rx_enqueue(rx_frame.clone()).unwrap();
        }

        let t0 = Instant::now();

        // Phase 1: Freeze & transient snapshot (NetStack + TLS 1.3)
        let stack_snap = stack.snapshot_transient();
        let tls_snap_single = if tls_conns == 1 {
            Some(single_tls.snapshot(SnapshotKind::Transient))
        } else {
            None
        };
        let tls_snap_table = if tls_conns > 1 {
            Some(tls_table.snapshot_compact(SnapshotKind::Transient))
        } else {
            None
        };
        let t_snap = Instant::now();

        // Phase 2: Exact byte-cursor SharedMemNicPort unconsumed RX drain
        let drained = port.drain_rx_from_checked(consumer_idx).unwrap();
        debug_assert_eq!(drained.len(), queued_rx_frames);
        let t_drain = Instant::now();

        // Phase 3: Target worker restore (NetStack + standby TLS 1.3 lazy restore & commit)
        let restored_stack = NetStack::restore_snapshot(&stack_snap, tcp_cfg).unwrap();
        if let Some(st) = tls_snap_single {
            let mut layer = Tls13RecordLayer::from_state_standby(st).unwrap();
            layer.commit_standby();
            black_box(layer.write_seq());
        }
        if let Some(tbl_snap) = tls_snap_table {
            let mut restored_tbl = TlsConnTable::restore_compact_lazy(&tbl_snap, true).unwrap();
            restored_tbl.commit_standby_all();
            black_box(restored_tbl.len());
        }
        black_box(restored_stack.rx_consumer_idx());
        let t_end = Instant::now();

        if i >= warmup {
            snap_us.push((t_snap - t0).as_nanos() as f64 / 1_000.0);
            drain_us.push((t_drain - t_snap).as_nanos() as f64 / 1_000.0);
            restore_us.push((t_end - t_drain).as_nanos() as f64 / 1_000.0);
            total_us.push((t_end - t0).as_nanos() as f64 / 1_000.0);
        }
    }

    total_us.sort_by(|a, b| a.total_cmp(b));
    snap_us.sort_by(|a, b| a.total_cmp(b));
    drain_us.sort_by(|a, b| a.total_cmp(b));
    restore_us.sort_by(|a, b| a.total_cmp(b));

    println!(
        "  {label:<44} | total p50={:6.2} us p99={:6.2} us | snap={:5.2} drain={:5.2} restore={:5.2} us",
        percentile_us(&total_us, 0.50),
        percentile_us(&total_us, 0.99),
        percentile_us(&snap_us, 0.50),
        percentile_us(&drain_us, 0.50),
        percentile_us(&restore_us, 0.50),
    );
}

fn bench_live_migration() {
    println!(
        "\n=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ==="
    );
    bench_live_migration_cutover("1 TCP + 1 TLS conn, 16 queued x 1,500 B RX", 1, 16, 20, 200);
    bench_live_migration_cutover(
        "64 TCP + 64 TLS conns, 64 queued x 1,500 B RX",
        64,
        64,
        10,
        100,
    );
}

fn main() {
    println!("=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===");
    bench_sandbox_to_sandbox_bulk();
    bench_nat_switch_edge_rtt();
    bench_live_migration();
}
