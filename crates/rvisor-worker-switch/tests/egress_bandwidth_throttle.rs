#![forbid(unsafe_code)]

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    CaptureEgressSink, EgressBandwidthLimit, EgressBlock, EgressPolicy, InMemoryAliasDirectory,
    InMemoryLocationDirectory, InMemoryNicPort, IpCidr, ManualClock, MockUpstreamResolver,
    NicFrame, RateLimits, SandboxRegistration, Switch, SwitchConfig, SwitchError,
    UdpTunnelTransport, WardenNicHandle, build_ipv4_udp_packet, build_ipv6_udp_packet,
};

struct TestHarness {
    switch: Switch,
    clock: Arc<ManualClock>,
    sink: Arc<CaptureEgressSink>,
}

impl TestHarness {
    fn new() -> Self {
        let cfg = SwitchConfig::new(1, 1, [0x41u8; 32], [0x5Au8; 32]);
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let transport = Arc::new(UdpTunnelTransport::bind(bind_addr).expect("bind 127.0.0.1:0"));
        let clock = Arc::new(ManualClock::new(1_000));
        let sink = Arc::new(CaptureEgressSink::new());
        let switch = Switch::new(
            cfg,
            transport,
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            Some(sink.clone()),
        )
        .expect("create switch");
        Self {
            switch,
            clock,
            sink,
        }
    }

    fn register_sandbox(
        &self,
        job_id: JobId,
        public_ip: Ipv4Addr,
        port_base: u16,
        egress_policy: EgressPolicy,
    ) -> (Ipv6Addr, WardenNicHandle) {
        let (port, warden) = InMemoryNicPort::pair(256);
        let ipv6 = self
            .switch
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: 1,
                network_id: 1,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![EgressBlock {
                    region_id: 1,
                    public_ipv4: public_ip,
                    port_base,
                    port_len: 1_000,
                }],
                dedicated_ingress_ips: vec![],
                egress_policy,
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .expect("register sandbox");
        (ipv6, warden)
    }
}

fn external_udp_frame(
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    total_bytes: usize,
) -> NicFrame {
    assert!(total_bytes >= 28);
    let payload = vec![0xCDu8; total_bytes - 28];
    let pkt = build_ipv4_udp_packet(src_ip, dst_ip, src_port, 9000, &payload);
    assert_eq!(pkt.len(), total_bytes);
    NicFrame::new_ip(pkt)
}

#[test]
fn switch_external_egress_burst_and_steady_state_pacing() {
    let h = TestHarness::new();
    let job_a = JobId::new(1, 1);
    let src_ip = Ipv4Addr::new(198, 51, 100, 10);
    let dst_ip = Ipv4Addr::new(203, 0, 113, 1);
    let policy = EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(0, 0, 0, 0), 0)]);
    let (_ipv6, warden) = h.register_sandbox(job_a, src_ip, 10_000, policy);

    assert_eq!(
        h.switch.egress_bandwidth_limit(job_a),
        Some(EgressBandwidthLimit::UNLIMITED)
    );
    let handle = h
        .switch
        .egress_bandwidth_handle(job_a)
        .expect("egress bandwidth handle");
    assert_eq!(handle.job_id(), job_a);
    assert!(!handle.is_capped());

    // 1. Uncapped: all 20 x 1,000 B external frames forward at t=1000 with zero throttling.
    for _ in 0..20 {
        warden
            .tx_send(external_udp_frame(src_ip, 10_001, dst_ip, 1_000))
            .unwrap();
    }
    h.switch.poll_sandbox_tx();
    assert_eq!(h.sink.take_all().len(), 20);
    assert_eq!(h.switch.stats().egress_bandwidth_throttled_drops, 0);
    assert_eq!(h.switch.stats().egress_bandwidth_throttled_bytes, 0);

    // 2. Cap at 8 Mbps (1,000 B/ms) with 4,000 B burst: 4 frames pass immediately, 6 drop.
    let cap = EgressBandwidthLimit::from_mbps(8, 4_000);
    h.switch
        .set_egress_bandwidth_limit(job_a, cap)
        .expect("set cap");
    assert_eq!(h.switch.egress_bandwidth_limit(job_a), Some(cap));
    assert!(handle.is_capped());

    for _ in 0..10 {
        warden
            .tx_send(external_udp_frame(src_ip, 10_001, dst_ip, 1_000))
            .unwrap();
    }
    h.switch.poll_sandbox_tx();
    assert_eq!(h.sink.take_all().len(), 4);
    assert_eq!(h.switch.stats().egress_bandwidth_throttled_drops, 6);
    assert_eq!(h.switch.stats().egress_bandwidth_throttled_bytes, 6_000);

    // 3. Steady-state pacing: advance 1 ms -> refills 1,000 B -> 1 passes, 2 drop.
    h.clock.advance_ms(1);
    for _ in 0..3 {
        warden
            .tx_send(external_udp_frame(src_ip, 10_001, dst_ip, 1_000))
            .unwrap();
    }
    h.switch.poll_sandbox_tx();
    assert_eq!(h.sink.take_all().len(), 1);

    // Advance 3 ms -> refills 3,000 B -> 3 pass, 1 drops.
    h.clock.advance_ms(3);
    for _ in 0..4 {
        warden
            .tx_send(external_udp_frame(src_ip, 10_001, dst_ip, 1_000))
            .unwrap();
    }
    h.switch.poll_sandbox_tx();
    assert_eq!(h.sink.take_all().len(), 3);

    // Verify SwitchStats and lock-free EgressBandwidthHandle::stats() agree exactly.
    let sw_stats = h.switch.stats();
    let h_stats = handle.stats();
    assert_eq!(sw_stats.egress_bandwidth_throttled_drops, 9);
    assert_eq!(sw_stats.egress_bandwidth_throttled_bytes, 9_000);
    assert_eq!(h_stats.limit, cap);
    assert_eq!(h_stats.passed_frames, 8);
    assert_eq!(h_stats.passed_bytes, 8_000);
    assert_eq!(h_stats.throttled_frames, 9);
    assert_eq!(h_stats.throttled_bytes, 9_000);
}

#[test]
fn per_sandbox_isolation_and_internal_ipv6_traffic_uncapped() {
    let h = TestHarness::new();
    let job_a = JobId::new(1, 10);
    let job_b = JobId::new(1, 11);
    let src_a = Ipv4Addr::new(198, 51, 100, 20);
    let src_b = Ipv4Addr::new(198, 51, 100, 21);
    let dst_ext = Ipv4Addr::new(203, 0, 113, 2);
    let allow_all = EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(0, 0, 0, 0), 0)]);

    let (ipv6_a, warden_a) = h.register_sandbox(job_a, src_a, 20_000, allow_all.clone());
    let (ipv6_b, warden_b) = h.register_sandbox(job_b, src_b, 21_000, allow_all);

    // Throttle sandbox A to 1 Mbps with a tiny 1,000 B burst (1 frame at t=0).
    h.switch
        .set_egress_bandwidth_limit(job_a, EgressBandwidthLimit::from_mbps(1, 1_000))
        .unwrap();

    // Send 5 external frames from A (only 1 passes) and 5 external frames from B (all 5 pass).
    for _ in 0..5 {
        warden_a
            .tx_send(external_udp_frame(src_a, 20_001, dst_ext, 1_000))
            .unwrap();
        warden_b
            .tx_send(external_udp_frame(src_b, 21_001, dst_ext, 1_000))
            .unwrap();
    }
    h.switch.poll_sandbox_tx();
    let delivered = h.sink.take_all();
    let from_a = delivered.iter().filter(|p| p.job_id == job_a).count();
    let from_b = delivered.iter().filter(|p| p.job_id == job_b).count();
    assert_eq!(from_a, 1);
    assert_eq!(from_b, 5);
    assert_eq!(h.switch.stats().egress_bandwidth_throttled_drops, 4);

    // Sandbox A's external bucket is now empty at t=1000, yet internal IPv6 sandbox-to-sandbox
    // frames from A -> B must remain completely uncapped and deliver 100%.
    let internal_frame = NicFrame::new_ip(build_ipv6_udp_packet(
        ipv6_a,
        ipv6_b,
        4000,
        5000,
        &vec![0x55u8; 1_400],
    ));
    for _ in 0..10 {
        warden_a.tx_send(internal_frame.clone()).unwrap();
    }
    h.switch.poll_sandbox_tx();

    let mut rx_b = Vec::new();
    let received = warden_b.rx_recv_batch(&mut rx_b, 32);
    assert_eq!(received, 10);
    // Throttled drop counters did not change for internal traffic.
    assert_eq!(h.switch.stats().egress_bandwidth_throttled_drops, 4);
}

#[test]
fn dynamic_update_policy_denied_does_not_burn_tokens_and_unknown_job_errors() {
    let h = TestHarness::new();
    let job_a = JobId::new(1, 30);
    let unknown = JobId::new(9, 999);
    let src_ip = Ipv4Addr::new(198, 51, 100, 30);
    let allowed_dst = Ipv4Addr::new(203, 0, 113, 10);
    let denied_dst = Ipv4Addr::new(198, 51, 100, 99);

    // Unknown job_id checks.
    assert!(matches!(
        h.switch
            .set_egress_bandwidth_limit(unknown, EgressBandwidthLimit::from_mbps(10, 4_000)),
        Err(SwitchError::SandboxNotFound(id)) if id == unknown
    ));
    assert_eq!(h.switch.egress_bandwidth_limit(unknown), None);
    assert!(h.switch.egress_bandwidth_handle(unknown).is_none());

    // Policy allows only 203.0.113.0/24; everything else is denied.
    let policy = EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24)]);
    let (_ipv6, warden) = h.register_sandbox(job_a, src_ip, 30_000, policy);

    // Cap at 8 Mbps, 3,000 B burst (3 x 1,000 B packets).
    h.switch
        .set_egress_bandwidth_limit(job_a, EgressBandwidthLimit::from_mbps(8, 3_000))
        .unwrap();

    // Send 10 policy-denied packets first: they must NOT burn bandwidth tokens!
    for _ in 0..10 {
        warden
            .tx_send(external_udp_frame(src_ip, 30_001, denied_dst, 1_000))
            .unwrap();
    }
    h.switch.poll_sandbox_tx();
    assert_eq!(h.sink.take_all().len(), 0);
    assert_eq!(h.switch.stats().egress_policy_drops, 10);
    assert_eq!(h.switch.stats().egress_bandwidth_throttled_drops, 0);

    // Full 3,000 B burst is still available for policy-allowed packets.
    for _ in 0..5 {
        warden
            .tx_send(external_udp_frame(src_ip, 30_001, allowed_dst, 1_000))
            .unwrap();
    }
    h.switch.poll_sandbox_tx();
    assert_eq!(h.sink.take_all().len(), 3);
    assert_eq!(h.switch.stats().egress_bandwidth_throttled_drops, 2);

    // Dynamically lifting the cap to UNLIMITED immediately unblocks traffic without waiting.
    h.switch
        .set_egress_bandwidth_limit(job_a, EgressBandwidthLimit::UNLIMITED)
        .unwrap();
    for _ in 0..10 {
        warden
            .tx_send(external_udp_frame(src_ip, 30_001, allowed_dst, 1_000))
            .unwrap();
    }
    h.switch.poll_sandbox_tx();
    assert_eq!(h.sink.take_all().len(), 10);
    assert_eq!(h.switch.stats().egress_bandwidth_throttled_drops, 2);
}
