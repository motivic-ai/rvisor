#![forbid(unsafe_code)]

//! Real end-to-end UDP wire integration tests between `rvisor-infra-edge`
//! (`EdgeRouter` / `EdgeUdpNode`) and `rvisor-worker-switch` (`Switch`).
//!
//! Spins up real `EdgeUdpNode` and TWO real `Switch` instances bound to
//! `127.0.0.1:0` and proves bit-for-bit canonical `RVTN` tunnel interoperability
//! across egress outbound/return, live move cutover with `Moved` cache updates,
//! dedicated public IP ingress + ICMPv4 PMTUD quoted-header errors, and
//! control-endpoint `/48` isolation (both plain and intra-region HMAC-SHA256).

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::control_stream::{DEFAULT_CONTROL_PREFIX_48, derive_control_ipv6};
use rvisor_infra_edge::crypto::{
    CryptoError, aead_seal_in_place, derive_relay_subkey, hmac_sha256, hmac_sha256_parts,
};
use rvisor_infra_edge::packet::{
    ICMP_CODE_FRAG_NEEDED, ICMP_DEST_UNREACHABLE, build_ipv4_icmp_error,
    build_ipv4_tcp_packet as edge_build_ipv4_tcp, build_ipv4_udp_packet as edge_build_ipv4_udp,
};
use rvisor_infra_edge::port_blocks::{
    AllocatorPortBlockLookup, PoolConfig, PoolId, PortBlockAllocator,
};
use rvisor_infra_edge::router::{
    EdgeRouter, EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory, LookupResult, SandboxLocation,
};
use rvisor_infra_edge::tunnel::{
    HairpinError, MovedPayload as EdgeMovedPayload, RelayEnvelopePrefix,
    TunnelFlags as EdgeTunnelFlags, TunnelHeader as EdgeTunnelHeader,
    TunnelMessageType as EdgeTunnelMessageType, decode_intra_region_frame,
    encode_intra_region_frame_into, open_hairpin_frame, seal_hairpin_frame,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    AeadEnvelopePrefix as SwitchAeadPrefix, DedicatedIngressIp, EgressBlock, EgressPolicy,
    ImportedSandboxState, InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort,
    IpCidr, ManualClock, MeshSet, MockUpstreamResolver, MovedPayload as SwitchMovedPayload,
    NicFrame, NicFrameFlags, NonceGenerator, RateLimits, SandboxRegistration, Switch, SwitchConfig,
    TransportMeta, TunnelCrypto, TunnelError, TunnelFlags as SwitchTunnelFlags,
    TunnelHeader as SwitchTunnelHeader, TunnelMessageType as SwitchTunnelMessageType,
    UdpTunnelTransport, build_ipv4_tcp_packet, build_ipv6_tcp_packet, decode_tunnel_datagram,
    encode_tunnel_datagram, parse_ip_packet, tcp_flags,
};

fn bind_udp_loopback() -> UdpSocket {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    sock.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set_read_timeout");
    sock
}

fn recv_udp(sock: &UdpSocket) -> Vec<u8> {
    let mut buf = [0u8; 65_536];
    let (n, _) = sock.recv_from(&mut buf).expect("recv_from udp");
    buf[..n].to_vec()
}

fn poll_until(switches: &[&Switch], timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !pred() {
        let mut work = 0usize;
        for sw in switches {
            work += sw.poll_once();
        }
        if pred() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for edge <-> switch condition after {timeout:?}"
        );
        if work == 0 {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn spawn_switch(
    worker_id: u64,
    region_id: u16,
    intra_region_key: Option<[u8; 32]>,
    edge_tunnel_addr: SocketAddr,
    locations: Arc<InMemoryLocationDirectory>,
    clock: Arc<ManualClock>,
) -> Switch {
    let mut cfg = SwitchConfig::new(worker_id, region_id, [0x3Cu8; 32], [0xA5u8; 32]);
    cfg.tunnel_crypto.intra_region_key = intra_region_key;
    cfg.edge_addrs.insert(region_id, edge_tunnel_addr);
    cfg.default_edge_addr = Some(edge_tunnel_addr);
    cfg.authenticated_edges.insert(edge_tunnel_addr);

    let transport = Arc::new(
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind switch 127.0.0.1:0"),
    );
    Switch::new(
        cfg,
        transport,
        locations,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
    )
    .expect("create switch")
}

fn make_seq_udp(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    seq: u32,
) -> Vec<u8> {
    let mut body = b"SEQ-".to_vec();
    body.extend_from_slice(&seq.to_be_bytes());
    edge_build_ipv4_udp(src_ip, dst_ip, src_port, dst_port, &body)
}

fn extract_seq_udp(frame: &NicFrame) -> u32 {
    let parsed = parse_ip_packet(&frame.payload).expect("valid IPv4 packet");
    let TransportMeta::Udp {
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected UDP packet, got {:?}", parsed.transport);
    };
    let body = &frame.payload[payload_offset..payload_offset + payload_len];
    assert_eq!(&body[..4], b"SEQ-");
    u32::from_be_bytes(body[4..8].try_into().unwrap())
}

fn run_full_edge_switch_e2e_suite(intra_region_key: Option<[u8; 32]>) {
    let internet_peer = bind_udp_loopback();
    let internet_peer_addr = internet_peer.local_addr().unwrap();

    let region_id = 1u16;
    let shared_ip = Ipv4Addr::new(198, 51, 100, 10);
    let dedicated_ip = Ipv4Addr::new(198, 51, 100, 77);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 50);
    let router_ip = Ipv4Addr::new(203, 0, 113, 1);

    let job_id = JobId::new(1, 1001);
    let sibling_id = JobId::new(1, 1002);
    let tenant_id = 7u64;
    let network_id = 42u64;

    // Allocate a real T10 egress port block for `job_id`.
    let allocator = Arc::new(RwLock::new(
        PortBlockAllocator::new(PoolConfig::default()).unwrap(),
    ));
    let grant = {
        let mut alloc = allocator.write().unwrap();
        alloc
            .register_address(PoolId::Shared, shared_ip, region_id)
            .unwrap();
        alloc.allocate_block(PoolId::Shared, job_id, 1_000).unwrap()
    };
    let egress_sport = grant.first_port() + 5;

    let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    edge_dir.set_dedicated_ip(IpAddr::V4(dedicated_ip), LookupResult::Found(job_id));

    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let mut local_dedicated = HashSet::new();
    local_dedicated.insert(IpAddr::V4(dedicated_ip));

    let edge_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            shared_egress_ips: shared_ips,
            local_dedicated_ips: local_dedicated,
            intra_region_key,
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
        Some(internet_peer_addr),
    )
    .expect("spawn EdgeUdpNode");

    // Spin up TWO real worker switches (`worker 1` and `worker 2`) on `127.0.0.1:0`.
    let sw_locations = Arc::new(InMemoryLocationDirectory::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let sw1 = spawn_switch(
        1,
        region_id,
        intra_region_key,
        edge.tunnel_addr(),
        Arc::clone(&sw_locations),
        Arc::clone(&clock),
    );
    let sw2 = spawn_switch(
        2,
        region_id,
        intra_region_key,
        edge.tunnel_addr(),
        Arc::clone(&sw_locations),
        Arc::clone(&clock),
    );

    let egress_block = EgressBlock {
        region_id,
        public_ipv4: shared_ip,
        port_base: grant.first_port(),
        port_len: grant.port_count,
    };
    let dedicated_entry = DedicatedIngressIp {
        region_id,
        ip: IpAddr::V4(dedicated_ip),
    };
    let egress_policy = EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24)]);

    // Register `job_id` on worker 1 at epoch 1.
    let (port1, warden1) = InMemoryNicPort::pair(2048);
    let _sb_v6 = sw1
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id,
            network_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 100_000,
            egress_blocks: vec![egress_block],
            dedicated_ingress_ips: vec![dedicated_entry],
            egress_policy: egress_policy.clone(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port1),
            imported_state: None,
        })
        .expect("register sandbox on sw1");

    edge_dir.set_location(
        job_id,
        LookupResult::Found(SandboxLocation {
            job_id,
            worker_id: 1,
            worker_addr: sw1.local_tunnel_addr(),
            epoch: PlacementEpoch(1),
            network_id,
            region_id,
        }),
    );

    // =========================================================================
    // 1. Egress outbound + return path over real UDP canonical RVTN tunnel
    // =========================================================================

    // Spoofed source port outside assigned egress block must be dropped by Switch 1.
    let spoofed_pkt = build_ipv4_tcp_packet(
        shared_ip,
        remote_ip,
        grant.last_port() + 1,
        443,
        10,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    warden1.tx_send(NicFrame::new_ip(spoofed_pkt)).unwrap();
    sw1.poll_once();
    assert_eq!(sw1.stats().spoofed_egress_drops, 1);

    // Legitimate outbound packet from worker-registered port block -> Switch 1 -> Edge -> Internet.
    let outbound_pkt = build_ipv4_tcp_packet(
        shared_ip,
        remote_ip,
        egress_sport,
        443,
        1_000,
        0,
        tcp_flags::SYN | tcp_flags::PSH,
        65535,
        b"outbound-egress-req",
    );
    warden1
        .tx_send(NicFrame::new_ip(outbound_pkt.clone()))
        .unwrap();
    sw1.poll_once();
    assert_eq!(sw1.stats().egress_forwarded_datagrams, 1);

    let arrived_internet = recv_udp(&internet_peer);
    assert_eq!(
        arrived_internet, outbound_pkt,
        "Edge must emit exact outbound IPv4 packet tunneled from Switch 1"
    );

    // Return packet from Internet -> Edge (port-block lookup) -> Switch 1 -> sandbox RX ring.
    let return_pkt = edge_build_ipv4_tcp(
        remote_ip,
        shared_ip,
        443,
        egress_sport,
        5_000,
        1_020,
        0x18,
        b"return-egress-reply",
    );
    internet_peer
        .send_to(&return_pkt, edge.internet_addr())
        .unwrap();

    let mut rx1 = Vec::new();
    poll_until(&[&sw1], Duration::from_secs(2), || {
        warden1.rx_recv_batch(&mut rx1, 16);
        !rx1.is_empty()
    });
    assert_eq!(rx1.len(), 1);
    assert_eq!(rx1[0].payload, return_pkt);
    assert_eq!(edge.metrics().egress_returns_routed, 1);

    // =========================================================================
    // 2. Live move cutover (worker 1 epoch 1 -> worker 2 epoch 2) + Moved cache update
    // =========================================================================

    // Send 5 return UDP packets (0..5) via Edge -> Switch 1 RX ring (also ensures cache is warm on worker 1).
    let base_rx_idx = warden1.rx_producer_idx();
    for seq in 0u32..5 {
        let pkt = make_seq_udp(remote_ip, shared_ip, 9000, egress_sport, seq);
        internet_peer.send_to(&pkt, edge.internet_addr()).unwrap();
    }
    poll_until(&[&sw1], Duration::from_secs(2), || {
        warden1.rx_producer_idx() >= base_rx_idx + 5
    });
    assert_eq!(warden1.rx_producer_idx(), base_rx_idx + 5);

    // Warden 1 peeks all 5, consumes ONLY [0, 1], and publishes rx_consumer_idx = base_rx_idx + 2!
    let mut peeked = Vec::new();
    assert_eq!(warden1.rx_peek_batch(base_rx_idx, &mut peeked, 5), 5);
    let mut consumed_total: Vec<u32> = peeked[..2].iter().map(extract_seq_udp).collect();
    assert_eq!(consumed_total, vec![0, 1]);
    warden1.publish_rx_consumer_idx(base_rx_idx + 2);
    assert_eq!(warden1.rx_consumer_idx(), base_rx_idx + 2);

    // Target worker 2 prepares move-in for epoch 2.
    sw2.prepare_move_in(
        job_id,
        PlacementEpoch(2),
        network_id,
        0,
        MeshSet::EMPTY,
        Some(sw1.local_tunnel_addr()),
    )
    .expect("prepare_move_in on sw2");

    // Source worker 1 executes begin_move_out -> drains ONLY unconsumed [2, 3, 4] to Switch 2!
    let move_out = sw1
        .begin_move_out(
            job_id,
            warden1.rx_consumer_idx(),
            2,
            sw2.local_tunnel_addr(),
            region_id,
            PlacementEpoch(2),
        )
        .expect("begin_move_out on sw1");
    assert_eq!(move_out.drained_frames, 3);

    poll_until(&[&sw2], Duration::from_secs(2), || {
        sw2.stats().move_in_buffered_frames == 3
    });

    // Edge STILL has stale location (worker 1, epoch 1). Send straggler packet 5 ->
    // Edge sends to stale Switch 1 -> Switch 1 forwards straggler to Switch 2 AND sends canonical
    // `RVTN` `Moved` control frame directly to Edge!
    let straggler_5 = make_seq_udp(remote_ip, shared_ip, 9000, egress_sport, 5);
    internet_peer
        .send_to(&straggler_5, edge.internet_addr())
        .unwrap();

    poll_until(&[&sw1, &sw2], Duration::from_secs(2), || {
        sw1.stats().move_out_stragglers_forwarded == 1
            && sw1.stats().moved_control_sent == 1
            && sw2.stats().move_in_buffered_frames == 4
            && edge.metrics().moved_updates_applied == 1
    });

    // Confirm Edge's location cache updated purely from Switch 1's canonical `Moved` frame!
    let cached_after_moved = edge
        .cached_location(job_id)
        .expect("edge must hold updated location in cache");
    assert_eq!(cached_after_moved.worker_id, 2);
    assert_eq!(cached_after_moved.worker_addr, sw2.local_tunnel_addr());
    assert_eq!(cached_after_moved.epoch, PlacementEpoch(2));

    // Attach moved sandbox on Switch 2 -> delivers buffered [2, 3, 4, 5] in exact order!
    let (port2, warden2) = InMemoryNicPort::pair(2048);
    let move_in = sw2
        .attach_moved_sandbox(SandboxRegistration {
            job_id,
            tenant_id,
            network_id,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: 100_000,
            egress_blocks: vec![egress_block],
            dedicated_ingress_ips: vec![dedicated_entry],
            egress_policy: egress_policy.clone(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port2),
            imported_state: Some(ImportedSandboxState::SealedToken(
                move_out.sealed_state_token,
            )),
        })
        .expect("attach_moved_sandbox on sw2");
    assert_eq!(move_in.delivered_buffered_frames, 4);

    // Send subsequent return packets 6 & 7 -> Edge routes DIRECTLY to Switch 2 (Switch 1 sees 0 new datagrams)!
    let sw1_rx_before = sw1.stats().tunnel_rx_datagrams;
    for seq in 6u32..8 {
        let pkt = make_seq_udp(remote_ip, shared_ip, 9000, egress_sport, seq);
        internet_peer.send_to(&pkt, edge.internet_addr()).unwrap();
    }

    let mut rx2 = Vec::new();
    poll_until(&[&sw1, &sw2], Duration::from_secs(2), || {
        warden2.rx_recv_batch(&mut rx2, 16);
        rx2.len() >= 6
    });
    assert_eq!(
        sw1.stats().tunnel_rx_datagrams,
        sw1_rx_before,
        "after canonical Moved frame, Edge must send directly to Switch 2 with zero traffic to stale Switch 1"
    );

    let worker2_seqs: Vec<u32> = rx2.iter().map(extract_seq_udp).collect();
    assert_eq!(worker2_seqs, vec![2, 3, 4, 5, 6, 7]);
    consumed_total.extend(worker2_seqs);
    assert_eq!(
        consumed_total,
        vec![0, 1, 2, 3, 4, 5, 6, 7],
        "live move cutover must deliver exact sequence with zero loss and zero duplicates"
    );

    // =========================================================================
    // 3. Dedicated public IP ingress + ICMPv4 Fragmentation Needed quoted-header error
    // =========================================================================

    // (a) Dedicated IPv4 ingress -> Edge -> Switch 2 -> sandbox RX ring (with DEDICATED_INGRESS flag).
    let ded_pkt = edge_build_ipv4_tcp(remote_ip, dedicated_ip, 51234, 443, 1, 0, 0x02, b"DED-SYN");
    internet_peer
        .send_to(&ded_pkt, edge.internet_addr())
        .unwrap();

    rx2.clear();
    poll_until(&[&sw2], Duration::from_secs(2), || {
        warden2.rx_recv_batch(&mut rx2, 16);
        !rx2.is_empty()
    });
    assert_eq!(rx2.len(), 1);
    assert!(
        rx2[0]
            .header
            .flags
            .contains(NicFrameFlags::DEDICATED_INGRESS)
    );
    assert_eq!(rx2[0].payload, ded_pkt);

    // (b) ICMPv4 Fragmentation Needed (type 3, code 4, MTU 1380) quoting sandbox's shared-IPv4 outbound TCP.
    let quoted_outbound = build_ipv4_tcp_packet(
        shared_ip,
        remote_ip,
        egress_sport,
        443,
        2_000,
        5_000,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        b"mtu-exceeding-segment",
    );
    let pmtud_shared = build_ipv4_icmp_error(
        router_ip,
        shared_ip,
        ICMP_DEST_UNREACHABLE,
        ICMP_CODE_FRAG_NEEDED,
        1380,
        &quoted_outbound,
    );
    internet_peer
        .send_to(&pmtud_shared, edge.internet_addr())
        .unwrap();

    // (c) ICMPv4 Fragmentation Needed addressed to dedicated public IP.
    let quoted_ded = build_ipv4_tcp_packet(
        dedicated_ip,
        remote_ip,
        443,
        51234,
        10,
        1,
        tcp_flags::ACK,
        65535,
        b"ded-mtu-segment",
    );
    let pmtud_ded = build_ipv4_icmp_error(
        router_ip,
        dedicated_ip,
        ICMP_DEST_UNREACHABLE,
        ICMP_CODE_FRAG_NEEDED,
        1400,
        &quoted_ded,
    );
    internet_peer
        .send_to(&pmtud_ded, edge.internet_addr())
        .unwrap();

    rx2.clear();
    poll_until(&[&sw2], Duration::from_secs(2), || {
        warden2.rx_recv_batch(&mut rx2, 16);
        rx2.len() >= 2
    });
    assert_eq!(rx2.len(), 2);
    assert_eq!(rx2[0].payload, pmtud_shared);
    assert!(
        !rx2[0]
            .header
            .flags
            .contains(NicFrameFlags::DEDICATED_INGRESS)
    );
    assert_eq!(rx2[1].payload, pmtud_ded);
    assert!(
        rx2[1]
            .header
            .flags
            .contains(NicFrameFlags::DEDICATED_INGRESS)
    );
    assert_eq!(edge.metrics().icmp_errors_routed, 2);
    assert_eq!(edge.metrics().dedicated_ingress_routed, 2);

    // =========================================================================
    // 4. Control-endpoint isolation (`fd00:7276:0001::/48`)
    // =========================================================================

    // Register a sibling sandbox in the SAME tenant & SAME network on Switch 2.
    let (sib_port, sib_warden) = InMemoryNicPort::pair(256);
    let sib_v6 = sw2
        .register_sandbox(SandboxRegistration {
            job_id: sibling_id,
            tenant_id,
            network_id,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 100_000,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(sib_port),
            imported_state: None,
        })
        .expect("register sibling sandbox");

    let target_ctrl_v6 = derive_control_ipv6(DEFAULT_CONTROL_PREFIX_48, job_id);
    assert_eq!(target_ctrl_v6, sw2.address_config().control_ipv6(job_id));

    let edge_ctrl_src = Ipv6Addr::new(0xfd00, 0x7276, 0x0001, 0, 0, 0, 0, 1);
    let ctrl_pkt = build_ipv6_tcp_packet(
        edge_ctrl_src,
        target_ctrl_v6,
        40_000,
        2222,
        1,
        0,
        tcp_flags::SYN | tcp_flags::PSH,
        65535,
        b"exec-pty-authenticated-frame",
    );

    // (a) Authenticated edge sends canonical `CONTROL_ENDPOINT` frame -> delivered to sandbox control RX!
    edge.send_control_packet(job_id, &ctrl_pkt)
        .expect("authenticated edge must send control packet");

    rx2.clear();
    poll_until(&[&sw2], Duration::from_secs(2), || {
        warden2.rx_recv_batch(&mut rx2, 16);
        !rx2.is_empty()
    });
    assert_eq!(rx2.len(), 1);
    assert!(
        rx2[0]
            .header
            .flags
            .contains(NicFrameFlags::CONTROL_ENDPOINT)
    );
    assert_eq!(rx2[0].payload, ctrl_pkt);
    assert_eq!(sw2.stats().control_endpoint_delivered, 1);

    // (b) Unauthenticated peer spoofing a `CONTROL_ENDPOINT` frame (even with valid HMAC!) -> DROPPED!
    let unauth_peer = bind_udp_loopback();
    let mut forged_ctrl = Vec::new();
    let forged_hdr = EdgeTunnelHeader::data(
        job_id,
        network_id,
        PlacementEpoch(2),
        region_id,
        region_id,
        EdgeTunnelFlags::CONTROL_ENDPOINT,
        ctrl_pkt.len() as u32,
    );
    encode_intra_region_frame_into(
        &forged_hdr,
        &ctrl_pkt,
        intra_region_key.as_ref(),
        &mut forged_ctrl,
    )
    .unwrap();
    unauth_peer
        .send_to(&forged_ctrl, sw2.local_tunnel_addr())
        .unwrap();

    // (c) Sibling sandbox (same tenant & network) sending directly to `fd00:7276:0001::/48` -> DROPPED!
    let sibling_probe = build_ipv6_tcp_packet(
        sib_v6,
        target_ctrl_v6,
        55_000,
        2222,
        1,
        0,
        tcp_flags::SYN,
        65535,
        b"lateral-control-probe",
    );
    sib_warden.tx_send(NicFrame::new_ip(sibling_probe)).unwrap();

    poll_until(&[&sw2], Duration::from_secs(2), || {
        sw2.stats().unauthenticated_control_drops == 1 && sw2.stats().control_prefix_drops == 1
    });

    rx2.clear();
    warden2.rx_recv_batch(&mut rx2, 16);
    assert!(
        rx2.is_empty(),
        "neither unauthenticated peer nor sibling sandbox may reach control RX"
    );
    assert_eq!(sw2.stats().control_endpoint_delivered, 1);
}

#[test]
fn edge_switch_e2e_udp_dataplane_plain() {
    run_full_edge_switch_e2e_suite(None);
}

#[test]
fn edge_switch_e2e_udp_dataplane_intra_region_hmac() {
    run_full_edge_switch_e2e_suite(Some([0x7Au8; 32]));
}

#[test]
fn canonical_rvtn_wire_format_bit_for_bit_parity() {
    let job_id = JobId::new(11, 0x0102_0304_0506_0708);
    let network_id = 0x1122_3344_5566_7788u64;
    let epoch = PlacementEpoch(99);
    let payload = b"bit-for-bit canonical RVTN wire parity payload";

    // 1. Header parity for both version N (2) and N - 1 (1)
    for version in [1u8, 2u8] {
        let mut sw_hdr = SwitchTunnelHeader::data(
            job_id,
            network_id,
            epoch,
            1,
            2,
            SwitchTunnelFlags::DEDICATED_INGRESS
                .union(SwitchTunnelFlags::EGRESS_RETURN)
                .union(SwitchTunnelFlags::CONTROL_ENDPOINT)
                .union(SwitchTunnelFlags::EGRESS_OUTBOUND)
                .union(SwitchTunnelFlags::EDGE_INGRESS),
            payload.len() as u32,
        );
        sw_hdr.version = version;

        let mut edge_hdr = EdgeTunnelHeader::data(
            job_id,
            network_id,
            epoch,
            1,
            2,
            EdgeTunnelFlags::DEDICATED_INGRESS
                .union(EdgeTunnelFlags::EGRESS_RETURN)
                .union(EdgeTunnelFlags::CONTROL_ENDPOINT)
                .union(EdgeTunnelFlags::EGRESS_OUTBOUND)
                .union(EdgeTunnelFlags::EDGE_INGRESS),
            payload.len() as u32,
        );
        edge_hdr.version = version;

        let sw_raw = sw_hdr.encode().unwrap();
        let edge_raw = edge_hdr.encode().unwrap();
        assert_eq!(
            sw_raw, edge_raw,
            "48-byte TunnelHeader must match bit-for-bit (v{version})"
        );
        assert_eq!(SwitchTunnelHeader::decode(&edge_raw).unwrap(), sw_hdr);
        assert_eq!(EdgeTunnelHeader::decode(&sw_raw).unwrap(), edge_hdr);
    }

    assert_eq!(
        rvisor_worker_switch::DEFAULT_EDGE_INGRESS_PREFIX,
        rvisor_infra_edge::router::DEFAULT_EDGE_INGRESS_PREFIX_48,
        "default edge-ingress /48 prefix must match across switch and edge"
    );
    assert_eq!(
        rvisor_worker_switch::AddressConfig::default().edge_ingress_prefix,
        EdgeRouterConfig::default().edge_ingress_prefix_48,
        "default AddressConfig and EdgeRouterConfig edge-ingress prefixes must match"
    );

    // 2. MovedPayload parity (IPv4 and IPv6)
    for addr_str in ["127.0.0.1:41234", "[2001:db8::42]:54321"] {
        let addr: SocketAddr = addr_str.parse().unwrap();
        let sw_moved = SwitchMovedPayload {
            new_worker_id: 777,
            new_epoch: PlacementEpoch(42),
            new_region_id: 3,
            new_worker_addr: addr,
        };
        let edge_moved = EdgeMovedPayload {
            new_worker_id: 777,
            new_epoch: PlacementEpoch(42),
            new_region_id: 3,
            new_worker_addr: addr,
        };
        let sw_bytes = sw_moved.encode();
        let edge_bytes = edge_moved.encode();
        assert_eq!(
            sw_bytes, edge_bytes,
            "40-byte MovedPayload must match bit-for-bit ({addr_str})"
        );
        assert_eq!(SwitchMovedPayload::decode(&edge_bytes).unwrap(), sw_moved);
        assert_eq!(EdgeMovedPayload::decode(&sw_bytes).unwrap(), edge_moved);
    }

    // 3. UnknownSandbox parity
    let sw_unk =
        rvisor_worker_switch::encode_unknown_sandbox_frame(job_id, network_id, epoch, 1, 1)
            .unwrap();
    let edge_unk =
        rvisor_infra_edge::tunnel::encode_unknown_sandbox_frame(job_id, network_id, epoch, 1, 1)
            .unwrap();
    assert_eq!(sw_unk, edge_unk);
    assert_eq!(
        EdgeTunnelHeader::decode(&sw_unk).unwrap().msg_type,
        EdgeTunnelMessageType::UnknownSandbox
    );
    assert_eq!(
        SwitchTunnelHeader::decode(&edge_unk).unwrap().msg_type,
        SwitchTunnelMessageType::UnknownSandbox
    );

    // 4. Intra-region HMAC-SHA256 interoperability (Switch -> Edge and Edge -> Switch)
    let mac_key = [0x5Au8; 32];
    let aead_key = [0xA5u8; 32];
    let crypto = TunnelCrypto {
        inter_region_key: aead_key,
        inter_region_key_id: 7,
        intra_region_key: Some(mac_key),
    };
    let nonce_gen = NonceGenerator::new();

    let sw_intra_hdr = SwitchTunnelHeader::data(
        job_id,
        network_id,
        epoch,
        1,
        1,
        SwitchTunnelFlags::EGRESS_OUTBOUND,
        0,
    );
    let sw_hmac_wire = encode_tunnel_datagram(sw_intra_hdr, payload, &crypto, &nonce_gen).unwrap();
    let (dec_edge_hdr, dec_edge_body) =
        decode_intra_region_frame(&sw_hmac_wire, Some(&mac_key)).unwrap();
    assert_eq!(dec_edge_hdr.job_id, job_id);
    assert!(dec_edge_hdr.flags.contains(EdgeTunnelFlags::AUTHENTICATED));
    assert!(
        dec_edge_hdr
            .flags
            .contains(EdgeTunnelFlags::EGRESS_OUTBOUND)
    );
    assert_eq!(dec_edge_body, payload);

    let mut edge_hmac_wire = Vec::new();
    let edge_intra_hdr = EdgeTunnelHeader::data(
        job_id,
        network_id,
        epoch,
        1,
        1,
        EdgeTunnelFlags::EGRESS_RETURN,
        0,
    );
    encode_intra_region_frame_into(
        &edge_intra_hdr,
        payload,
        Some(&mac_key),
        &mut edge_hmac_wire,
    )
    .unwrap();
    let (dec_sw_hdr, dec_sw_body) = decode_tunnel_datagram(&edge_hmac_wire, 1, &crypto).unwrap();
    assert_eq!(dec_sw_hdr.job_id, job_id);
    assert!(dec_sw_hdr.flags.contains(SwitchTunnelFlags::AUTHENTICATED));
    assert!(dec_sw_hdr.flags.contains(SwitchTunnelFlags::EGRESS_RETURN));
    assert_eq!(dec_sw_body, payload);

    // 5. The edge relay and switch inter-region envelopes reject each other.
    let hairpin_hdr = EdgeTunnelHeader::data(
        job_id,
        network_id,
        epoch,
        1,
        2,
        EdgeTunnelFlags::HAIRPIN_RETURN.union(EdgeTunnelFlags::DEDICATED_INGRESS),
        0,
    );
    let edge_prefix = RelayEnvelopePrefix {
        key_id: 7,
        sender: [0xa1; 16],
        seq: 12345,
    };
    let subkey = derive_relay_subkey(&aead_key, 1, 2, 7, &edge_prefix.sender);
    let edge_aead_wire = seal_hairpin_frame(&hairpin_hdr, &subkey, edge_prefix, payload).unwrap();
    assert_eq!(&edge_aead_wire[48..74], &edge_prefix.encode());
    let (edge_meta, edge_body) = open_hairpin_frame(&edge_aead_wire, &subkey).unwrap();
    assert_eq!(edge_meta.header.job_id, job_id);
    assert_eq!(
        edge_meta.header.msg_type,
        EdgeTunnelMessageType::HairpinEncap
    );
    assert!(edge_meta.header.flags.contains(EdgeTunnelFlags::ENCRYPTED));
    assert!(
        edge_meta
            .header
            .flags
            .contains(EdgeTunnelFlags::HAIRPIN_RETURN)
    );
    assert_eq!(edge_meta.prefix(), edge_prefix);
    assert_eq!(edge_body, payload);
    assert!(decode_tunnel_datagram(&edge_aead_wire, 2, &crypto).is_err());

    let mut sw_hairpin_hdr = SwitchTunnelHeader::data(
        job_id,
        network_id,
        epoch,
        1,
        2,
        SwitchTunnelFlags::HAIRPIN_OUTBOUND,
        0,
    );
    sw_hairpin_hdr.msg_type = SwitchTunnelMessageType::HairpinEncap;
    let sw_aead_wire =
        encode_tunnel_datagram(sw_hairpin_hdr, payload, &crypto, &nonce_gen).unwrap();
    let (sw_header, sw_body) = decode_tunnel_datagram(&sw_aead_wire, 2, &crypto).unwrap();
    assert_eq!(sw_header.job_id, job_id);
    assert_eq!(sw_header.msg_type, SwitchTunnelMessageType::HairpinEncap);
    assert!(sw_header.flags.contains(SwitchTunnelFlags::ENCRYPTED));
    assert!(
        sw_header
            .flags
            .contains(SwitchTunnelFlags::HAIRPIN_OUTBOUND)
    );
    let sw_prefix = SwitchAeadPrefix::decode(&sw_aead_wire[48..64], sw_header.version).unwrap();
    assert_eq!(sw_prefix.key_id, crypto.inter_region_key_id);
    assert_eq!(sw_prefix.encode(), sw_aead_wire[48..64]);
    assert_eq!(sw_body, payload);
    assert!(open_hairpin_frame(&sw_aead_wire, &subkey).is_err());

    let seal_edge_layout = |key: &[u8; 32]| {
        let mut frame = edge_aead_wire[..74].to_vec();
        let mut body = payload.to_vec();
        let tag = aead_seal_in_place(key, &edge_prefix.nonce(), &frame, &mut body);
        frame.extend(body);
        frame.extend(tag);
        frame
    };
    assert_eq!(
        open_hairpin_frame(&seal_edge_layout(&aead_key), &subkey),
        Err(HairpinError::Crypto(CryptoError::AuthenticationFailed))
    );

    let prk = hmac_sha256(b"rvisor edge relay v1", &aead_key);
    let raw_subkey = hmac_sha256_parts(
        &prk,
        &[
            b"sender subkey",
            &hairpin_hdr.src_region_id.to_le_bytes(),
            &hairpin_hdr.dst_region_id.to_le_bytes(),
            &edge_prefix.key_id.to_le_bytes(),
            &edge_prefix.sender,
            &[1],
        ],
    );
    assert_eq!(seal_edge_layout(&raw_subkey), edge_aead_wire);
    let subkey_crypto = TunnelCrypto {
        inter_region_key: raw_subkey,
        ..crypto
    };
    let sw_subkey_wire =
        encode_tunnel_datagram(sw_hairpin_hdr, payload, &subkey_crypto, &nonce_gen).unwrap();
    assert!(matches!(
        decode_tunnel_datagram(&sw_subkey_wire, 2, &crypto),
        Err(TunnelError::AuthenticationFailed)
    ));
}
