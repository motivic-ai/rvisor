#![forbid(unsafe_code)]

//! Switch dataplane and policy microbenchmark suite:
//! - Same-worker 64 KiB GSO forwarding throughput
//! - Cross-switch UDP tunnel GSO segmentation + GRO coalescing throughput (32 KiB frames)
//! - Inter-region ChaCha20-Poly1305 encrypted UDP tunnel throughput
//! - Switch-side 2 KiB PQ split-SNI first-flight inspection latency & steady-state check
//! - 10,000-sandbox zero-netns registration latency
//!
//! Run in release mode:
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench switch_dataplane_bench
//! ```

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    EgressDecision, EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory,
    InMemoryNicPort, LocationEntry, ManualClock, MeshSet, MockUpstreamResolver, NicFrame, NicPort,
    RateLimits, SandboxPolicyEngine, SandboxRegistration, Switch, SwitchConfig, TransportMeta,
    UdpTunnelTransport, WardenNicHandle, build_ipv4_tcp_packet, build_ipv6_tcp_packet,
    build_ipv6_udp_packet, build_tls_client_hello, parse_ip_packet, parse_ip_packet_with_gso,
    tcp_flags,
};

struct BenchCluster {
    locations: Arc<InMemoryLocationDirectory>,
    aliases: Arc<InMemoryAliasDirectory>,
    upstream: Arc<MockUpstreamResolver>,
    clock: Arc<ManualClock>,
    inter_region_key: [u8; 32],
    policy_token_key: [u8; 32],
}

impl BenchCluster {
    fn new() -> Self {
        Self {
            locations: Arc::new(InMemoryLocationDirectory::new()),
            aliases: Arc::new(InMemoryAliasDirectory::new()),
            upstream: Arc::new(MockUpstreamResolver::new()),
            clock: Arc::new(ManualClock::new(1_000)),
            inter_region_key: [0x3Cu8; 32],
            policy_token_key: [0xA5u8; 32],
        }
    }

    fn spawn_switch(&self, worker_id: u64, region_id: u16) -> Switch {
        let cfg = SwitchConfig::new(
            worker_id,
            region_id,
            self.inter_region_key,
            self.policy_token_key,
        );
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let transport = Arc::new(UdpTunnelTransport::bind(bind_addr).expect("bind 127.0.0.1:0"));
        Switch::new(
            cfg,
            transport,
            Arc::clone(&self.locations) as Arc<dyn rvisor_worker_switch::LocationLookup>,
            Arc::clone(&self.aliases) as Arc<dyn rvisor_worker_switch::AliasDirectory>,
            Arc::clone(&self.upstream) as Arc<dyn rvisor_worker_switch::UpstreamResolver>,
            Arc::clone(&self.clock) as Arc<dyn rvisor_worker_switch::MonotonicClock>,
            None,
        )
        .expect("create switch")
    }

    fn register_sandbox(
        &self,
        sw: &Switch,
        job_id: JobId,
        tenant_id: u64,
        network_id: u64,
    ) -> (Ipv6Addr, WardenNicHandle) {
        let (port, warden) = InMemoryNicPort::pair(2048);
        let ipv6 = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id,
                network_id,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![],
                dedicated_ingress_ips: vec![],
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .expect("register sandbox");
        self.locations.upsert(LocationEntry {
            job_id,
            worker_id: sw.worker_id(),
            worker_addr: sw.local_tunnel_addr(),
            region_id: sw.region_id(),
            epoch: PlacementEpoch(1),
            tenant_id,
            environment_id: 0,
            network_id,
            mesh_ids: MeshSet::EMPTY,
        });
        (ipv6, warden)
    }
}

fn main() {
    let cluster = BenchCluster::new();

    // 1. Local same-worker 64 KiB GSO forwarding throughput
    let sw_local = cluster.spawn_switch(10, 1);
    let (ip_l1, w_l1) = cluster.register_sandbox(&sw_local, JobId::new(1, 1), 1, 1);
    let (ip_l2, w_l2) = cluster.register_sandbox(&sw_local, JobId::new(1, 2), 1, 1);
    let payload_64k = vec![0x42u8; 65_536];
    let gso_local = NicFrame::new_gso_tcp(
        build_ipv6_tcp_packet(
            ip_l1,
            ip_l2,
            4000,
            5000,
            1,
            1,
            tcp_flags::ACK,
            65535,
            &payload_64k,
        ),
        1460,
        true,
    );
    const LOCAL_ITERS: usize = 512;
    let mut rx_sink = Vec::with_capacity(64);
    let t0 = Instant::now();
    for _ in 0..LOCAL_ITERS {
        w_l1.tx_send(gso_local.clone()).unwrap();
        sw_local.poll_sandbox_tx();
        rx_sink.clear();
        w_l2.rx_recv_batch(&mut rx_sink, 64);
    }
    let local_dt = t0.elapsed();
    let local_bytes = (LOCAL_ITERS * payload_64k.len()) as f64;
    let local_gbps = (local_bytes * 8.0) / local_dt.as_secs_f64() / 1e9;
    let local_ns_per_frame = local_dt.as_nanos() as f64 / LOCAL_ITERS as f64;

    // 2. Cross-switch real UDP tunnel GSO segmentation + GRO coalescing throughput (32 KiB frames)
    let sw_r1 = cluster.spawn_switch(11, 1);
    let sw_r2 = cluster.spawn_switch(12, 1);
    let (ip_r1, w_r1) = cluster.register_sandbox(&sw_r1, JobId::new(2, 1), 1, 2);
    let (ip_r2, w_r2) = cluster.register_sandbox(&sw_r2, JobId::new(2, 2), 1, 2);
    let payload_32k = vec![0x55u8; 32_768];
    const TUNNEL_ITERS: usize = 64;
    let t1 = Instant::now();
    let mut seq = 1u32;
    let mut total_rx_bytes = 0usize;
    for _ in 0..TUNNEL_ITERS {
        let pkt = build_ipv6_tcp_packet(
            ip_r1,
            ip_r2,
            4100,
            5100,
            seq,
            1,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            &payload_32k,
        );
        seq = seq.wrapping_add(payload_32k.len() as u32);
        w_r1.tx_send(NicFrame::new_gso_tcp(pkt, 1440, true))
            .unwrap();
        sw_r1.poll_sandbox_tx();
        for _ in 0..40 {
            sw_r2.poll_tunnel_rx();
            rx_sink.clear();
            w_r2.rx_recv_batch(&mut rx_sink, 64);
            for f in &rx_sink {
                if let Some(p) = parse_ip_packet_with_gso(&f.payload, false)
                    && let TransportMeta::Tcp { payload_len, .. } = p.transport
                {
                    total_rx_bytes += payload_len;
                }
            }
            if total_rx_bytes >= (seq - 1) as usize {
                break;
            }
        }
    }
    let tunnel_dt = t1.elapsed();
    let tunnel_mbps = (total_rx_bytes as f64 * 8.0) / tunnel_dt.as_secs_f64() / 1e6;

    // 3. Inter-region ChaCha20-Poly1305 encrypted UDP tunnel throughput
    let sw_e1 = cluster.spawn_switch(13, 1);
    let sw_e2 = cluster.spawn_switch(14, 2);
    let (ip_e1, w_e1) = cluster.register_sandbox(&sw_e1, JobId::new(3, 1), 1, 3);
    let (ip_e2, w_e2) = cluster.register_sandbox(&sw_e2, JobId::new(3, 2), 1, 3);
    let enc_pkt = build_ipv6_udp_packet(ip_e1, ip_e2, 7000, 8000, &vec![0x99u8; 1400]);
    const ENC_ITERS: usize = 500;
    let t2 = Instant::now();
    let mut enc_rx = 0usize;
    for _ in 0..ENC_ITERS {
        w_e1.tx_send(NicFrame::new_ip(enc_pkt.clone())).unwrap();
        sw_e1.poll_sandbox_tx();
        sw_e2.poll_tunnel_rx();
        rx_sink.clear();
        enc_rx += w_e2.rx_recv_batch(&mut rx_sink, 64);
    }
    for _ in 0..20 {
        if enc_rx >= ENC_ITERS {
            break;
        }
        sw_e2.poll_tunnel_rx();
        rx_sink.clear();
        enc_rx += w_e2.rx_recv_batch(&mut rx_sink, 64);
    }
    let enc_dt = t2.elapsed();
    let enc_mbps = ((enc_rx * 1400) as f64 * 8.0) / enc_dt.as_secs_f64() / 1e6;

    // 4. Switch-side SNI first-flight inspection latency & remembered-verdict overhead
    let mut engine = SandboxPolicyEngine::new(EgressPolicy::allow_domains(["*.example.com"]));
    let src_v4 = Ipv4Addr::new(198, 51, 100, 1);
    let dst_v4 = Ipv4Addr::new(93, 184, 216, 34);
    engine.record_learned_allowance(IpAddr::V4(dst_v4), "api.example.com", u64::MAX);
    let pq_ch = build_tls_client_hello("api.example.com", 2048);

    const SNI_FLOWS: u16 = 500;
    let t3 = Instant::now();
    for i in 0..SNI_FLOWS {
        let sport = 20_000 + i;
        let syn = build_ipv4_tcp_packet(
            src_v4,
            dst_v4,
            sport,
            443,
            100,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        );
        let ps = parse_ip_packet(&syn).unwrap();
        let _ = engine.evaluate_egress(&ps, syn, 1_000);
        let p1 = build_ipv4_tcp_packet(
            src_v4,
            dst_v4,
            sport,
            443,
            101,
            1,
            tcp_flags::ACK,
            65535,
            &pq_ch[..1200],
        );
        let pp1 = parse_ip_packet(&p1).unwrap();
        let _ = engine.evaluate_egress(&pp1, p1, 1_000);
        let p2 = build_ipv4_tcp_packet(
            src_v4,
            dst_v4,
            sport,
            443,
            101 + 1200,
            1,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            &pq_ch[1200..],
        );
        let pp2 = parse_ip_packet(&p2).unwrap();
        assert!(matches!(
            engine.evaluate_egress(&pp2, p2, 1_000),
            EgressDecision::Allow(_)
        ));
    }
    let sni_dt = t3.elapsed();
    let sni_us_per_flow = sni_dt.as_secs_f64() * 1e6 / SNI_FLOWS as f64;

    // Remembered-verdict steady-state packet check
    let steady_pkt = build_ipv4_tcp_packet(
        src_v4,
        dst_v4,
        20_000,
        443,
        5000,
        1,
        tcp_flags::ACK,
        65535,
        &[0x11u8; 1400],
    );
    let steady_parsed = parse_ip_packet(&steady_pkt).unwrap();
    let mut deny_cfg = SwitchConfig::new(16, 1, [0u8; 32], [0u8; 32]);
    for port in [7000, 7001, 7002, 7003] {
        deny_cfg.deny_egress(SocketAddr::from((Ipv4Addr::new(10, 0, 0, 5), port)));
    }
    const STEADY_ITERS: usize = 50_000;
    let t4 = Instant::now();
    for _ in 0..STEADY_ITERS {
        assert!(
            std::hint::black_box(&deny_cfg)
                .refused_egress(&steady_parsed)
                .is_none()
        );
        let _ = engine.evaluate_egress(&steady_parsed, steady_pkt.clone(), 1_000);
    }
    let steady_ns_per_pkt = t4.elapsed().as_nanos() as f64 / STEADY_ITERS as f64;

    // 5. Sandbox registration latency (10,000 sandboxes, zero host netns/veth)
    let sw_reg = cluster.spawn_switch(15, 1);
    const REG_N: usize = 10_000;
    let reg_nics: Vec<Arc<dyn NicPort>> = (0..REG_N)
        .map(|_| Arc::new(InMemoryNicPort::pair(8).0) as Arc<dyn NicPort>)
        .collect();
    let t5 = Instant::now();
    for (i, nic) in reg_nics.into_iter().enumerate() {
        sw_reg
            .register_sandbox(SandboxRegistration {
                job_id: JobId::new((i % 64) as u16, (i as u64) + 1),
                tenant_id: (i % 100) as u64,
                network_id: (i % 100) as u64,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![],
                dedicated_ingress_ips: vec![],
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic,
                imported_state: None,
            })
            .unwrap();
    }
    let reg_dt = t5.elapsed();
    let reg_us_per_sb = reg_dt.as_secs_f64() * 1e6 / REG_N as f64;

    println!("=== rvisor-worker-switch Benchmark Results ===");
    println!(
        "  local 64 KiB GSO forwarding:      {local_gbps:.2} Gbps ({local_ns_per_frame:.0} ns/64KiB-frame)"
    );
    println!(
        "  cross-switch UDP GSO/GRO (32KiB): {tunnel_mbps:.1} Mbps ({total_rx_bytes} bytes verified)"
    );
    println!(
        "  inter-region ChaCha20-Poly1305:   {enc_mbps:.1} Mbps ({enc_rx}/{ENC_ITERS} x 1400B UDP)"
    );
    println!("  PQ 2 KiB split-SNI inspection:    {sni_us_per_flow:.2} us/flow");
    println!("  remembered-verdict steady-state:  {steady_ns_per_pkt:.1} ns/pkt");
    println!(
        "  sandbox registration (10k):       {reg_us_per_sb:.2} us/sandbox ({:.2} ms total)",
        reg_dt.as_secs_f64() * 1e3
    );

    assert_eq!(sw_reg.registered_sandbox_count(), REG_N);
    assert_eq!(total_rx_bytes, TUNNEL_ITERS * payload_32k.len());
    assert_eq!(enc_rx, ENC_ITERS);
}
