#![forbid(unsafe_code)]

//! Integration tests for edge-initiated ingress (`TunnelFlags::EDGE_INGRESS`) and stateless
//! sandbox replies in `rvisor-worker-switch`.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};
use rvisor_worker_switch::{
    EgressPolicy, EgressUplink, IPPROTO_ICMPV6, IPPROTO_TCP, ImportedSandboxState,
    InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort, MAX_EDGE_INGRESS_PEERS,
    ManualClock, MeshSet, MockUpstreamResolver, MonotonicClock, MovedPayload, NicFrame,
    NicFrameFlags, NicPort, NonceGenerator, RateLimits, SandboxRegistration, Switch, SwitchConfig,
    SwitchStats, TransportMeta, TunnelCrypto, TunnelError, TunnelFlags, TunnelHeader,
    TunnelMessageType, TunnelTransport, UdpTunnelTransport, VirtNicFrameHeader, WardenNicHandle,
    build_ipv4_tcp_packet, build_ipv6_tcp_packet, build_ipv6_udp_packet, decode_tunnel_datagram,
    encode_tunnel_datagram, parse_ip_packet, tcp_flags, transport_checksum_v6, verify_tcp_checksum,
};

const WAIT: Duration = Duration::from_secs(5);
const REGION: u16 = 1;
const INTRA_KEY: [u8; 32] = [0x5Au8; 32];
const INTER_KEY: [u8; 32] = [0x3Cu8; 32];
const POLICY_KEY: [u8; 32] = [0xA5u8; 32];

fn tunnel_crypto() -> TunnelCrypto {
    TunnelCrypto {
        inter_region_key: INTER_KEY,
        inter_region_key_id: 0,
        intra_region_key: Some(INTRA_KEY),
    }
}

fn edge_ip(id: u16) -> Ipv6Addr {
    Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, id)
}

fn build_ipv6_icmpv6_packet(
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    icmp_type: u8,
    icmp_code: u8,
    body: &[u8],
) -> Vec<u8> {
    let icmp_len = 8 + body.len();
    let mut pkt = vec![0u8; 40 + icmp_len];
    pkt[0] = 0x60;
    pkt[4..6].copy_from_slice(&(icmp_len as u16).to_be_bytes());
    pkt[6] = IPPROTO_ICMPV6;
    pkt[7] = 64;
    pkt[8..24].copy_from_slice(&src_ip.octets());
    pkt[24..40].copy_from_slice(&dst_ip.octets());
    pkt[40] = icmp_type;
    pkt[41] = icmp_code;
    pkt[48..].copy_from_slice(body);
    let csum = transport_checksum_v6(src_ip, dst_ip, IPPROTO_ICMPV6, &pkt[40..], 2);
    pkt[42..44].copy_from_slice(&csum.to_be_bytes());
    pkt
}

fn build_ipv6_with_ext_hdr_then_tcp(
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    ext_next_hdr: u8,
    ext_hdr: &[u8; 8],
    src_port: u16,
    dst_port: u16,
    flags: u8,
) -> Vec<u8> {
    let tcp_pkt =
        build_ipv6_tcp_packet(src_ip, dst_ip, src_port, dst_port, 10, 2, flags, 65535, &[]);
    let tcp_segment = &tcp_pkt[40..];
    let payload_len = ext_hdr.len() + tcp_segment.len();
    let mut pkt = Vec::with_capacity(40 + payload_len);
    pkt.extend_from_slice(&[0x60, 0, 0, 0]);
    pkt.extend_from_slice(&(payload_len as u16).to_be_bytes());
    pkt.push(ext_next_hdr);
    pkt.push(64);
    pkt.extend_from_slice(&src_ip.octets());
    pkt.extend_from_slice(&dst_ip.octets());
    pkt.extend_from_slice(ext_hdr);
    pkt.extend_from_slice(tcp_segment);
    pkt
}

#[derive(Default)]
struct CountingUplink {
    sent: AtomicU64,
}

impl EgressUplink for CountingUplink {
    fn send(&self, _job_id: JobId, _tenant_id: ProjectId, _frame: NicFrame) {
        self.sent.fetch_add(1, Ordering::Relaxed);
    }

    fn sandbox_removed(&self, _job_id: JobId) {}
}

struct EdgePeer {
    sock: UdpSocket,
    addr: SocketAddr,
    crypto: TunnelCrypto,
    nonce_gen: NonceGenerator,
}

impl EdgePeer {
    fn bind() -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind edge peer udp");
        sock.set_nonblocking(true).expect("set nonblocking");
        let addr = sock.local_addr().unwrap();
        Self {
            sock,
            addr,
            crypto: tunnel_crypto(),
            nonce_gen: NonceGenerator::new(),
        }
    }

    fn send_header(&self, dst: SocketAddr, hdr: TunnelHeader, inner: &[u8]) {
        let wire = encode_tunnel_datagram(hdr, inner, &self.crypto, &self.nonce_gen).unwrap();
        self.sock.send_to(&wire, dst).expect("send tunnel datagram");
    }

    fn send_frame(
        &self,
        dst: SocketAddr,
        job_id: JobId,
        network_id: u64,
        epoch: PlacementEpoch,
        flags: TunnelFlags,
        inner: &[u8],
    ) {
        let hdr = TunnelHeader::data(
            job_id,
            network_id,
            epoch,
            REGION,
            REGION,
            flags,
            inner.len() as u32,
        );
        self.send_header(dst, hdr, inner);
    }

    fn recv(&self, sw: &Switch) -> (TunnelHeader, Vec<u8>) {
        let mut datagram = None;
        poll_until("peer receives tunnel datagram", sw, || {
            datagram = self.try_recv();
            datagram.is_some()
        });
        datagram.unwrap()
    }

    fn try_recv(&self) -> Option<(TunnelHeader, Vec<u8>)> {
        let mut buf = [0u8; 65_536];
        match self.sock.recv_from(&mut buf) {
            Ok((n, _)) => Some(decode_tunnel_datagram(&buf[..n], REGION, &self.crypto).unwrap()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(e) => panic!("edge peer recv_from failed: {e}"),
        }
    }
}

fn spawn_switch_with_config(cfg: SwitchConfig, clock: Arc<ManualClock>) -> Switch {
    let transport = Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap());
    switch_on_transport(cfg, clock, transport)
}

fn switch_on_transport(
    cfg: SwitchConfig,
    clock: Arc<ManualClock>,
    transport: Arc<dyn TunnelTransport>,
) -> Switch {
    Switch::new(
        cfg,
        transport,
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
    )
    .expect("create switch")
}

fn spawn_switch(auth_edges: &[SocketAddr], clock: Arc<ManualClock>) -> Switch {
    let mut cfg = SwitchConfig::new(1, REGION, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto = tunnel_crypto();
    for &addr in auth_edges {
        cfg.authenticated_edges.insert(addr);
    }
    spawn_switch_with_config(cfg, clock)
}

fn register_sandbox(
    sw: &Switch,
    job_id: JobId,
    network_id: u64,
    epoch: PlacementEpoch,
    lease_deadline_ms: u64,
    rate_limits: RateLimits,
) -> (Ipv6Addr, WardenNicHandle) {
    let (port, warden) = InMemoryNicPort::pair(256);
    let ip = sw
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id: 10,
            network_id,
            epoch,
            lease_deadline_ms,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits,
            nic: Arc::new(port),
            imported_state: None,
        })
        .expect("register sandbox");
    (ip, warden)
}

fn poll_until(what: &str, sw: &Switch, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        if sw.poll_once() == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn wait_for_rx(sw: &Switch, count: u64) {
    poll_until("switch processes tunnel datagrams", sw, || {
        sw.stats().tunnel_rx_datagrams == count
    });
}

fn recv_one(warden: &WardenNicHandle) -> Option<NicFrame> {
    let mut out = Vec::new();
    warden.rx_recv_batch(&mut out, 1);
    out.into_iter().next()
}

#[test]
fn inbound_edge_ingress_validation_auth_and_delivery() {
    let auth_edge = EdgePeer::bind();
    let rogue_edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));
    let sw = spawn_switch(&[auth_edge.addr], Arc::clone(&clock));

    let job_a = JobId::new(1, 100);
    let job_b = JobId::new(1, 200);
    let (ip_a, warden_a) = register_sandbox(
        &sw,
        job_a,
        111,
        PlacementEpoch(3),
        50_000,
        RateLimits::UNLIMITED,
    );
    let (ip_b, warden_b) = register_sandbox(
        &sw,
        job_b,
        222,
        PlacementEpoch(3),
        50_000,
        RateLimits::UNLIMITED,
    );

    let e1 = edge_ip(1);
    let syn_to_a = build_ipv6_tcp_packet(e1, ip_a, 40000, 8080, 1, 0, tcp_flags::SYN, 65535, &[]);

    // 1. Authenticated edge delivers to sandbox even when header network_id differs and no mesh.
    auth_edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        9999,
        PlacementEpoch(3),
        TunnelFlags::EDGE_INGRESS,
        &syn_to_a,
    );
    let mut got = None;
    poll_until("edge ingress frame to job_a", &sw, || {
        got = recv_one(&warden_a);
        got.is_some()
    });
    let frame = got.unwrap();
    assert_eq!(frame.payload, syn_to_a);
    assert!(!frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT));
    assert!(
        !frame
            .header
            .flags
            .contains(NicFrameFlags::DEDICATED_INGRESS)
    );
    assert_eq!(sw.stats().edge_ingress_delivered, 1);
    assert_eq!(sw.stats().cross_tenant_drops, 0);

    // 2. Peer not in authenticated_edges -> dropped.
    rogue_edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        111,
        PlacementEpoch(3),
        TunnelFlags::EDGE_INGRESS,
        &syn_to_a,
    );
    poll_until("unauthenticated drop", &sw, || {
        sw.stats().edge_ingress_unauthenticated_drops == 1
    });
    assert!(recv_one(&warden_a).is_none());

    // 3. Wrong inner destination (job_b's address under job_a header) -> dropped.
    let wrong_dst = build_ipv6_tcp_packet(e1, ip_b, 40001, 8080, 1, 0, tcp_flags::SYN, 65535, &[]);
    auth_edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        111,
        PlacementEpoch(3),
        TunnelFlags::EDGE_INGRESS,
        &wrong_dst,
    );
    poll_until("wrong dst drop", &sw, || {
        sw.stats().edge_ingress_invalid_drops == 1
    });
    assert!(recv_one(&warden_a).is_none());
    assert!(recv_one(&warden_b).is_none());

    // 4. Inner source outside edge_ingress_prefix -> dropped.
    let bad_src = Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1);
    let wrong_src =
        build_ipv6_tcp_packet(bad_src, ip_a, 40002, 8080, 1, 0, tcp_flags::SYN, 65535, &[]);
    auth_edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        111,
        PlacementEpoch(3),
        TunnelFlags::EDGE_INGRESS,
        &wrong_src,
    );
    poll_until("wrong src drop", &sw, || {
        sw.stats().edge_ingress_invalid_drops == 2
    });

    // 5. Non-IPv6 inner packet -> dropped.
    let v4_pkt = build_ipv4_tcp_packet(
        Ipv4Addr::new(198, 51, 100, 1),
        Ipv4Addr::new(100, 64, 0, 2),
        40003,
        8080,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    auth_edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        111,
        PlacementEpoch(3),
        TunnelFlags::EDGE_INGRESS,
        &v4_pkt,
    );
    poll_until("non-ipv6 drop", &sw, || {
        sw.stats().edge_ingress_invalid_drops == 3
    });

    // 6. Conflicting CONTROL_ENDPOINT | EDGE_INGRESS -> dropped.
    auth_edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        111,
        PlacementEpoch(3),
        TunnelFlags::EDGE_INGRESS.union(TunnelFlags::CONTROL_ENDPOINT),
        &syn_to_a,
    );
    poll_until("conflicting flag drop", &sw, || {
        sw.stats().edge_ingress_invalid_drops == 4
    });

    // 7. Unregistered sandbox carrying EDGE_INGRESS -> dropped and counted.
    let unknown_job = JobId::new(1, 999);
    let unknown_ip = sw.address_config().sandbox_ipv6(unknown_job);
    let to_unknown =
        build_ipv6_tcp_packet(e1, unknown_ip, 40004, 80, 1, 0, tcp_flags::SYN, 65535, &[]);
    auth_edge.send_frame(
        sw.local_tunnel_addr(),
        unknown_job,
        111,
        PlacementEpoch(3),
        TunnelFlags::EDGE_INGRESS,
        &to_unknown,
    );
    poll_until("unregistered sandbox drop", &sw, || {
        sw.stats().edge_ingress_invalid_drops == 5
    });

    // 8. Stale epoch -> dropped via stale_epoch_drops (and does NOT record peer).
    let e_stale = edge_ip(99);
    let stale_pkt =
        build_ipv6_tcp_packet(e_stale, ip_a, 40005, 8080, 1, 0, tcp_flags::SYN, 65535, &[]);
    auth_edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        111,
        PlacementEpoch(2),
        TunnelFlags::EDGE_INGRESS,
        &stale_pkt,
    );
    poll_until("stale epoch drop", &sw, || {
        sw.stats().stale_epoch_drops == 1
    });
    assert_eq!(sw.edge_ingress_peer_count(), 1);

    // 9. Lease expired -> dropped via lease_fenced_drops (and does NOT record peer).
    clock.set_ms(60_000);
    auth_edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        111,
        PlacementEpoch(3),
        TunnelFlags::EDGE_INGRESS,
        &stale_pkt,
    );
    poll_until("lease fenced drop", &sw, || {
        sw.stats().lease_fenced_drops == 1
    });
    assert_eq!(sw.edge_ingress_peer_count(), 1);
    assert_eq!(sw.stats().edge_ingress_delivered, 1);
}

#[test]
fn inbound_edge_ingress_rejects_unexpected_combinations() {
    let auth_edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));
    let sw = spawn_switch(&[auth_edge.addr], clock);

    let job_a = JobId::new(1, 150);
    let (ip_a, warden_a) = register_sandbox(
        &sw,
        job_a,
        111,
        PlacementEpoch(3),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    let e1 = edge_ip(1);
    let syn_to_a = build_ipv6_tcp_packet(e1, ip_a, 40100, 8080, 1, 0, tcp_flags::SYN, 65535, &[]);

    let make_hdr = |msg_type: TunnelMessageType, src_region_id: u16, flags: TunnelFlags| {
        let mut hdr = TunnelHeader::data(
            job_a,
            111,
            PlacementEpoch(3),
            src_region_id,
            REGION,
            flags,
            syn_to_a.len() as u32,
        );
        hdr.msg_type = msg_type;
        hdr
    };

    let cases = [
        (
            "EDGE_INGRESS | ENCRYPTED",
            make_hdr(
                TunnelMessageType::Data,
                REGION,
                TunnelFlags::EDGE_INGRESS.union(TunnelFlags::ENCRYPTED),
            ),
        ),
        (
            "EDGE_INGRESS | CONTROL_ENDPOINT",
            make_hdr(
                TunnelMessageType::Data,
                REGION,
                TunnelFlags::EDGE_INGRESS.union(TunnelFlags::CONTROL_ENDPOINT),
            ),
        ),
        (
            "EDGE_INGRESS | DEDICATED_INGRESS",
            make_hdr(
                TunnelMessageType::Data,
                REGION,
                TunnelFlags::EDGE_INGRESS.union(TunnelFlags::DEDICATED_INGRESS),
            ),
        ),
        (
            "EDGE_INGRESS | EGRESS_RETURN",
            make_hdr(
                TunnelMessageType::Data,
                REGION,
                TunnelFlags::EDGE_INGRESS.union(TunnelFlags::EGRESS_RETURN),
            ),
        ),
        (
            "EDGE_INGRESS | HAIRPIN_RETURN",
            make_hdr(
                TunnelMessageType::Data,
                REGION,
                TunnelFlags::EDGE_INGRESS.union(TunnelFlags::HAIRPIN_RETURN),
            ),
        ),
        (
            "EDGE_INGRESS with HairpinEncap msg_type",
            make_hdr(
                TunnelMessageType::HairpinEncap,
                REGION,
                TunnelFlags::EDGE_INGRESS,
            ),
        ),
        (
            "EDGE_INGRESS with foreign src_region_id",
            make_hdr(
                TunnelMessageType::Data,
                REGION + 1,
                TunnelFlags::EDGE_INGRESS,
            ),
        ),
    ];

    for (idx, (label, hdr)) in cases.into_iter().enumerate() {
        auth_edge.send_header(sw.local_tunnel_addr(), hdr, &syn_to_a);
        let expected_drops = (idx + 1) as u64;
        poll_until(label, &sw, || {
            sw.stats().edge_ingress_invalid_drops == expected_drops
        });
        assert_eq!(
            sw.stats().crypto_auth_drops,
            0,
            "{label}: must be dropped by edge-ingress gate, not crypto decode"
        );
        assert_eq!(sw.stats().edge_ingress_delivered, 0, "{label}");
        assert_eq!(sw.edge_ingress_peer_count(), 0, "{label}");
        assert!(recv_one(&warden_a).is_none(), "{label}: nothing delivered");
    }

    // Confirm a clean EDGE_INGRESS frame still delivers to the same sandbox.
    auth_edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        111,
        PlacementEpoch(3),
        TunnelFlags::EDGE_INGRESS,
        &syn_to_a,
    );
    let mut delivered = None;
    poll_until("valid edge ingress frame after rejections", &sw, || {
        delivered = recv_one(&warden_a);
        delivered.is_some()
    });
    assert_eq!(delivered.unwrap().payload, syn_to_a);
    assert_eq!(sw.stats().edge_ingress_delivered, 1);
}

#[test]
fn edge_ingress_requires_local_destination_region() {
    let edge = EdgePeer::bind();
    let sw = spawn_switch(&[edge.addr], Arc::new(ManualClock::new(1_000)));
    let job = JobId::new(1, 150);
    let epoch = PlacementEpoch(3);
    let (ip, nic) = register_sandbox(&sw, job, 111, epoch, u64::MAX, RateLimits::UNLIMITED);
    let syn = build_ipv6_tcp_packet(
        edge_ip(1),
        ip,
        40100,
        8080,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    let mut header = TunnelHeader::data(
        job,
        111,
        epoch,
        REGION,
        REGION + 1,
        TunnelFlags::EDGE_INGRESS,
        syn.len() as u32,
    );
    edge.send_header(sw.local_tunnel_addr(), header, &syn);
    poll_until("foreign destination processed", &sw, || {
        sw.stats().tunnel_rx_datagrams == 1
    });
    assert_eq!(sw.stats().edge_ingress_invalid_drops, 1);
    assert!(recv_one(&nic).is_none());
    assert_eq!(sw.edge_ingress_peer_count(), 0);

    header.dst_region_id = REGION;
    edge.send_header(sw.local_tunnel_addr(), header, &syn);
    poll_until("local destination delivered", &sw, || {
        sw.stats().edge_ingress_delivered == 1
    });
    assert_eq!(recv_one(&nic).unwrap().payload, syn);
    assert_eq!(sw.edge_ingress_peer_count(), 1);
}

#[test]
fn replies_bypass_deny_all_and_uplink_and_filter_protocols_and_syn() {
    let edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));
    let sw = spawn_switch(&[edge.addr], Arc::clone(&clock));
    let uplink = Arc::new(CountingUplink::default());
    sw.set_egress_uplink(Arc::clone(&uplink) as Arc<dyn EgressUplink>)
        .expect("attach uplink");

    let job_a = JobId::new(2, 10);
    let job_b = JobId::new(2, 20);
    let (ip_a, warden_a) = register_sandbox(
        &sw,
        job_a,
        777,
        PlacementEpoch(4),
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    let (ip_b, _warden_b) = register_sandbox(
        &sw,
        job_b,
        777,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    let e1 = edge_ip(10);
    let unknown_edge = edge_ip(99);

    // First teach switch e1 -> edge.addr via an accepted EDGE_INGRESS frame.
    let syn = build_ipv6_tcp_packet(e1, ip_a, 50000, 80, 1, 0, tcp_flags::SYN, 65535, &[]);
    edge.send_frame(
        sw.local_tunnel_addr(),
        job_a,
        777,
        PlacementEpoch(4),
        TunnelFlags::EDGE_INGRESS,
        &syn,
    );
    poll_until("initial SYN delivered", &sw, || {
        recv_one(&warden_a).is_some()
    });

    // 1. TCP SYN-ACK from sandbox -> forwarded back to edge with EDGE_INGRESS, bypassing deny_all & uplink.
    let syn_ack = build_ipv6_tcp_packet(
        ip_a,
        e1,
        80,
        50000,
        10,
        2,
        tcp_flags::SYN | tcp_flags::ACK,
        65535,
        &[],
    );
    warden_a.tx_send(NicFrame::new_ip(syn_ack.clone())).unwrap();

    // 2. TCP data segment (PSH | ACK) -> forwarded back to edge with EDGE_INGRESS.
    let data_seg = build_ipv6_tcp_packet(
        ip_a,
        e1,
        80,
        50000,
        11,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        b"hello from sandbox",
    );
    warden_a
        .tx_send(NicFrame::new_ip(data_seg.clone()))
        .unwrap();

    // 3. ICMPv6 error (type 2: Packet Too Big) -> forwarded back to edge with EDGE_INGRESS.
    let icmp_ptb = build_ipv6_icmpv6_packet(ip_a, e1, 2, 0, &syn);
    warden_a
        .tx_send(NicFrame::new_ip(icmp_ptb.clone()))
        .unwrap();

    let mut received = Vec::new();
    poll_until("3 edge ingress replies", &sw, || {
        while let Some(pkt) = edge.try_recv() {
            received.push(pkt);
        }
        received.len() == 3
    });
    for (idx, expected_payload) in [&syn_ack, &data_seg, &icmp_ptb].into_iter().enumerate() {
        let (hdr, payload) = &received[idx];
        assert_eq!(hdr.msg_type, TunnelMessageType::Data);
        assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
        assert_eq!(hdr.job_id, job_a);
        assert_eq!(hdr.network_id, 777);
        assert_eq!(hdr.epoch, PlacementEpoch(4));
        assert_eq!(payload, expected_payload);
    }
    assert_eq!(uplink.sent.load(Ordering::Relaxed), 0);
    assert_eq!(sw.stats().egress_policy_drops, 0);
    assert_eq!(sw.stats().edge_ingress_reply_forwarded, 3);

    // 4. Initial TCP SYN (SYN set, ACK clear) from sandbox to edge -> dropped.
    let init_syn = build_ipv6_tcp_packet(ip_a, e1, 55000, 443, 1, 0, tcp_flags::SYN, 65535, &[]);
    warden_a.tx_send(NicFrame::new_ip(init_syn)).unwrap();
    poll_until("init SYN dropped", &sw, || {
        sw.stats().edge_ingress_reply_syn_drops == 1
    });

    // 5. UDP datagram from sandbox to edge -> dropped.
    let udp_pkt = build_ipv6_udp_packet(ip_a, e1, 55001, 5353, b"nope");
    warden_a.tx_send(NicFrame::new_ip(udp_pkt)).unwrap();
    poll_until("UDP dropped", &sw, || {
        sw.stats().edge_ingress_reply_proto_drops == 1
    });

    // 6. ICMPv6 echo request (type 128) from sandbox to edge -> dropped.
    let icmp_echo = build_ipv6_icmpv6_packet(ip_a, e1, 128, 0, b"ping");
    warden_a.tx_send(NicFrame::new_ip(icmp_echo)).unwrap();
    poll_until("ICMPv6 echo dropped", &sw, || {
        sw.stats().edge_ingress_reply_proto_drops == 2
    });

    // 7. Reply to an edge address never seen -> dropped.
    let to_unknown = build_ipv6_tcp_packet(
        ip_a,
        unknown_edge,
        80,
        50000,
        12,
        2,
        tcp_flags::ACK,
        65535,
        b"lost",
    );
    warden_a.tx_send(NicFrame::new_ip(to_unknown)).unwrap();
    poll_until("unknown edge dropped", &sw, || {
        sw.stats().edge_ingress_reply_unknown_peer_drops == 1
    });

    // 8. Spoofed source (job_b's private IP sent by job_a) -> spoofed_egress_drops.
    let spoofed =
        build_ipv6_tcp_packet(ip_b, e1, 80, 50000, 13, 2, tcp_flags::ACK, 65535, b"spoof");
    warden_a.tx_send(NicFrame::new_ip(spoofed)).unwrap();
    poll_until("spoofed source dropped", &sw, || {
        sw.stats().spoofed_egress_drops == 1
    });

    // 9. GSO TCP reply from sandbox -> segmented into MSS-sized frames carrying EDGE_INGRESS.
    let big_payload = vec![0x42u8; 3000];
    let gso_raw = build_ipv6_tcp_packet(
        ip_a,
        e1,
        80,
        50000,
        100,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        &big_payload,
    );
    let gso_frame = NicFrame {
        header: VirtNicFrameHeader::new(
            NicFrameFlags::GSO_TCP_V6.union(NicFrameFlags::CSUM_TX_PARTIAL),
            gso_raw.len() as u32,
            1000,
        ),
        payload: gso_raw,
    };
    warden_a.tx_send(gso_frame).unwrap();
    let mut gso_segs = Vec::new();
    poll_until("3 GSO reply segments", &sw, || {
        while let Some(pkt) = edge.try_recv() {
            gso_segs.push(pkt);
        }
        gso_segs.len() == 3
    });
    let mut reassembled = Vec::new();
    for (hdr, seg) in &gso_segs {
        assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
        assert!(
            verify_tcp_checksum(seg),
            "GSO segment checksum must be valid"
        );
        let parsed = parse_ip_packet(seg).unwrap();
        assert_eq!(parsed.src_ip, IpAddr::V6(ip_a));
        assert_eq!(parsed.dst_ip, IpAddr::V6(e1));
        if let TransportMeta::Tcp {
            payload_offset,
            payload_len,
            ..
        } = parsed.transport
        {
            reassembled.extend_from_slice(&seg[payload_offset..payload_offset + payload_len]);
        } else {
            panic!("expected TCP segment");
        }
    }
    assert_eq!(reassembled, big_payload);
    assert!(sw.stats().gso_segments_emitted >= 3);

    // Nothing went to the uplink and policy never dropped anything.
    assert_eq!(uplink.sent.load(Ordering::Relaxed), 0);
    assert_eq!(sw.stats().egress_policy_drops, 0);
}

#[test]
fn edge_ingress_icmpv6_errors_must_quote_the_request() {
    let edge = EdgePeer::bind();
    let sw = spawn_switch(&[edge.addr], Arc::new(ManualClock::new(1_000)));
    let job = JobId::new(1, 10);
    let epoch = PlacementEpoch(1);
    let (sandbox, warden) = register_sandbox(&sw, job, 77, epoch, u64::MAX, RateLimits::UNLIMITED);
    let ingress = edge_ip(1);
    let tcp =
        |src, dst| build_ipv6_tcp_packet(src, dst, 40000, 80, 1, 0, tcp_flags::SYN, 65535, &[]);
    let request = tcp(ingress, sandbox);
    edge.send_frame(
        sw.local_tunnel_addr(),
        job,
        77,
        epoch,
        TunnelFlags::EDGE_INGRESS,
        &request,
    );
    poll_until("edge request delivered", &sw, || {
        recv_one(&warden).is_some()
    });

    let error = |kind, quote: &[u8]| build_ipv6_icmpv6_packet(sandbox, ingress, kind, 0, quote);
    let quoted_icmp = |kind| build_ipv6_icmpv6_packet(ingress, sandbox, kind, 0, &[]);
    let mut wrong_version = request.clone();
    wrong_version[0] = 0x40;
    let other_sandbox = sw.address_config().sandbox_ipv6(JobId::new(1, 20));
    let mut padded = error(2, &request[..39]);
    padded.push(request[39]);
    let mut zero_length = error(2, &request);
    zero_length[4..6].fill(0);

    for (case, packet) in [
        ("no quote", error(2, &[])),
        ("no quote, type 1", error(1, &[])),
        ("no quote, type 3", error(3, &[])),
        ("no quote, type 4", error(4, &[])),
        ("39-byte quote", error(2, &request[..39])),
        ("wrong version", error(2, &wrong_version)),
        ("other ingress", error(2, &tcp(edge_ip(2), sandbox))),
        ("other sandbox", error(2, &tcp(ingress, other_sandbox))),
        (
            "quoted Destination Unreachable",
            error(2, &quoted_icmp(1)[..41]),
        ),
        ("quoted Redirect", error(2, &quoted_icmp(137)[..41])),
        ("padded 39-byte quote", padded),
        ("zero payload length", zero_length),
    ] {
        let before = sw.stats().edge_ingress_reply_proto_drops;
        warden.tx_send(NicFrame::new_ip(packet)).unwrap();
        sw.poll_once();
        assert_eq!(
            sw.stats().edge_ingress_reply_proto_drops,
            before + 1,
            "{case}"
        );
        assert_eq!(sw.stats().edge_ingress_reply_forwarded, 0, "{case}");
        assert!(edge.try_recv().is_none(), "{case}");
    }

    for (case, packet) in [
        ("40-byte TCP quote", error(2, &request[..40])),
        ("full TCP request", error(2, &request)),
        ("ICMPv6 type truncated", error(2, &quoted_icmp(1)[..40])),
        ("echo request", error(2, &quoted_icmp(128)[..41])),
        ("Destination Unreachable", error(1, &request)),
        ("Time Exceeded", error(3, &request)),
        ("Parameter Problem", error(4, &request)),
    ] {
        warden.tx_send(NicFrame::new_ip(packet.clone())).unwrap();
        let mut reply = None;
        poll_until(case, &sw, || {
            reply = edge.try_recv();
            reply.is_some()
        });
        let (header, payload) = reply.unwrap();
        assert!(header.flags.contains(TunnelFlags::EDGE_INGRESS), "{case}");
        assert_eq!(payload, packet, "{case}");
    }
}

#[test]
fn replies_with_ipv6_extension_or_fragment_headers_are_dropped() {
    let edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));
    let sw = spawn_switch(&[edge.addr], clock);

    let job = JobId::new(2, 30);
    let (sb_ip, warden) = register_sandbox(
        &sw,
        job,
        888,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    let e1 = edge_ip(20);
    let syn = build_ipv6_tcp_packet(e1, sb_ip, 52000, 80, 1, 0, tcp_flags::SYN, 65535, &[]);
    edge.send_frame(
        sw.local_tunnel_addr(),
        job,
        888,
        PlacementEpoch(1),
        TunnelFlags::EDGE_INGRESS,
        &syn,
    );
    poll_until("initial SYN delivered", &sw, || recv_one(&warden).is_some());

    // 1. IPv6 Hop-by-Hop Options (next header 0) followed by TCP ACK -> dropped.
    const IPPROTO_HOPOPTS: u8 = 0;
    let hop_by_hop_hdr: [u8; 8] = [IPPROTO_TCP, 0, 1, 4, 0, 0, 0, 0];
    let hopopts_reply = build_ipv6_with_ext_hdr_then_tcp(
        sb_ip,
        e1,
        IPPROTO_HOPOPTS,
        &hop_by_hop_hdr,
        80,
        52000,
        tcp_flags::PSH | tcp_flags::ACK,
    );
    warden.tx_send(NicFrame::new_ip(hopopts_reply)).unwrap();
    poll_until("hop-by-hop extension header reply dropped", &sw, || {
        sw.stats().edge_ingress_reply_proto_drops == 1
    });
    assert_eq!(sw.stats().edge_ingress_reply_forwarded, 0);
    assert!(edge.try_recv().is_none());

    // 2. IPv6 Fragment header (next header 44) followed by TCP ACK -> dropped.
    const IPPROTO_FRAGMENT: u8 = 44;
    let frag_hdr: [u8; 8] = [IPPROTO_TCP, 0, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01];
    let frag_reply = build_ipv6_with_ext_hdr_then_tcp(
        sb_ip,
        e1,
        IPPROTO_FRAGMENT,
        &frag_hdr,
        80,
        52000,
        tcp_flags::PSH | tcp_flags::ACK,
    );
    warden.tx_send(NicFrame::new_ip(frag_reply)).unwrap();
    poll_until("fragment header reply dropped", &sw, || {
        sw.stats().edge_ingress_reply_proto_drops == 2
    });
    assert_eq!(sw.stats().edge_ingress_reply_forwarded, 0);
    assert!(edge.try_recv().is_none());

    // 3. Plain IPv6 TCP ACK reply on the same flow still forwards normally.
    let plain_reply = build_ipv6_tcp_packet(
        sb_ip,
        e1,
        80,
        52000,
        10,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        b"ok",
    );
    warden
        .tx_send(NicFrame::new_ip(plain_reply.clone()))
        .unwrap();
    let mut got = None;
    poll_until("plain TCP reply forwarded", &sw, || {
        got = edge.try_recv();
        got.is_some()
    });
    assert_eq!(got.unwrap().1, plain_reply);
    assert_eq!(sw.stats().edge_ingress_reply_forwarded, 1);
}

#[test]
fn two_edges_receive_their_own_replies() {
    let edge1 = EdgePeer::bind();
    let edge2 = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));
    let sw = spawn_switch(&[edge1.addr, edge2.addr], clock);

    let job = JobId::new(1, 42);
    let (sb_ip, warden) = register_sandbox(
        &sw,
        job,
        50,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    let e1 = edge_ip(1);
    let e2 = edge_ip(2);

    let syn1 = build_ipv6_tcp_packet(e1, sb_ip, 30001, 80, 1, 0, tcp_flags::SYN, 65535, &[]);
    let syn2 = build_ipv6_tcp_packet(e2, sb_ip, 30002, 80, 1, 0, tcp_flags::SYN, 65535, &[]);
    edge1.send_frame(
        sw.local_tunnel_addr(),
        job,
        50,
        PlacementEpoch(1),
        TunnelFlags::EDGE_INGRESS,
        &syn1,
    );
    edge2.send_frame(
        sw.local_tunnel_addr(),
        job,
        50,
        PlacementEpoch(1),
        TunnelFlags::EDGE_INGRESS,
        &syn2,
    );
    let mut delivered = 0usize;
    poll_until("both SYNs delivered", &sw, || {
        while recv_one(&warden).is_some() {
            delivered += 1;
        }
        delivered == 2
    });

    let rep1 = build_ipv6_tcp_packet(
        sb_ip,
        e1,
        80,
        30001,
        10,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        b"for-edge-1",
    );
    let rep2 = build_ipv6_tcp_packet(
        sb_ip,
        e2,
        80,
        30002,
        20,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        b"for-edge-2",
    );
    warden.tx_send(NicFrame::new_ip(rep1.clone())).unwrap();
    warden.tx_send(NicFrame::new_ip(rep2.clone())).unwrap();

    let mut got1 = None;
    let mut got2 = None;
    poll_until("replies to edge1 and edge2", &sw, || {
        if got1.is_none() {
            got1 = edge1.try_recv();
        }
        if got2.is_none() {
            got2 = edge2.try_recv();
        }
        got1.is_some() && got2.is_some()
    });
    assert_eq!(got1.unwrap().1, rep1);
    assert_eq!(got2.unwrap().1, rep2);
    assert!(edge1.try_recv().is_none());
    assert!(edge2.try_recv().is_none());
}

#[test]
fn remembered_edge_map_is_bounded_and_evicts_oldest() {
    let edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));
    let sw = spawn_switch(&[edge.addr], clock);

    let job = JobId::new(1, 55);
    let (sb_ip, warden) = register_sandbox(
        &sw,
        job,
        10,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    // Send accepted EDGE_INGRESS frames from 65 distinct edge addresses (1..=65).
    for id in 1u16..=(MAX_EDGE_INGRESS_PEERS as u16 + 1) {
        let pkt = build_ipv6_tcp_packet(
            edge_ip(id),
            sb_ip,
            40000 + id,
            80,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        );
        edge.send_frame(
            sw.local_tunnel_addr(),
            job,
            10,
            PlacementEpoch(1),
            TunnelFlags::EDGE_INGRESS,
            &pkt,
        );
        let expected = u64::from(id);
        poll_until("edge ingress frame accepted", &sw, || {
            while recv_one(&warden).is_some() {}
            sw.stats().edge_ingress_delivered == expected
        });
        assert!(sw.edge_ingress_peer_count() <= MAX_EDGE_INGRESS_PEERS);
    }

    assert_eq!(sw.edge_ingress_peer_count(), MAX_EDGE_INGRESS_PEERS);

    // Oldest entry (edge_ip(1)) was evicted -> reply to it is dropped as unknown peer.
    let rep_evicted = build_ipv6_tcp_packet(
        sb_ip,
        edge_ip(1),
        80,
        40001,
        2,
        2,
        tcp_flags::ACK,
        65535,
        &[],
    );
    warden.tx_send(NicFrame::new_ip(rep_evicted)).unwrap();
    poll_until("evicted oldest peer dropped", &sw, || {
        sw.stats().edge_ingress_reply_unknown_peer_drops == 1
    });

    // Entry 2 and newest entry 65 are still present and receive replies.
    for id in [2u16, MAX_EDGE_INGRESS_PEERS as u16 + 1] {
        let rep = build_ipv6_tcp_packet(
            sb_ip,
            edge_ip(id),
            80,
            40000 + id,
            2,
            2,
            tcp_flags::ACK,
            65535,
            b"ok",
        );
        warden.tx_send(NicFrame::new_ip(rep.clone())).unwrap();
        let mut got = None;
        poll_until("surviving peer reply", &sw, || {
            got = edge.try_recv();
            got.is_some()
        });
        assert_eq!(got.unwrap().1, rep);
    }
}

#[test]
fn edge_ingress_buffered_during_move_in_and_records_peer() {
    let edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));
    let mut cfg = SwitchConfig::new(2, REGION, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto = tunnel_crypto();
    cfg.authenticated_edges.insert(edge.addr);
    let sw_dst = spawn_switch_with_config(cfg, clock);

    let job_id = JobId::new(1, 301);
    let sb_ip = sw_dst.address_config().sandbox_ipv6(job_id);
    let e1 = edge_ip(11);

    sw_dst
        .prepare_move_in(job_id, PlacementEpoch(2), 55, 0, MeshSet::EMPTY, None)
        .expect("prepare_move_in");

    let syn = build_ipv6_tcp_packet(e1, sb_ip, 41000, 8080, 1, 0, tcp_flags::SYN, 65535, &[]);

    // Stale epoch is dropped and must NOT buffer or record peer.
    edge.send_frame(
        sw_dst.local_tunnel_addr(),
        job_id,
        9999,
        PlacementEpoch(1),
        TunnelFlags::EDGE_INGRESS,
        &syn,
    );
    poll_until("stale epoch drop during move-in", &sw_dst, || {
        sw_dst.stats().stale_epoch_drops == 1
    });
    assert_eq!(sw_dst.stats().move_in_buffered_frames, 0);
    assert_eq!(sw_dst.edge_ingress_peer_count(), 0);

    // Valid epoch with differing network_id -> buffered as NORMAL and peer recorded.
    edge.send_frame(
        sw_dst.local_tunnel_addr(),
        job_id,
        9999,
        PlacementEpoch(2),
        TunnelFlags::EDGE_INGRESS,
        &syn,
    );
    poll_until("buffered edge ingress frame", &sw_dst, || {
        sw_dst.stats().move_in_buffered_frames == 1
    });
    assert_eq!(sw_dst.stats().cross_tenant_drops, 0);
    assert_eq!(sw_dst.stats().edge_ingress_invalid_drops, 0);
    assert_eq!(sw_dst.edge_ingress_peer_count(), 1);

    // Complete move-in attach -> buffered frame is delivered as NORMAL.
    let (dst_port, dst_warden) = InMemoryNicPort::pair(256);
    let move_in = sw_dst
        .attach_moved_sandbox(SandboxRegistration {
            job_id,
            tenant_id: 10,
            network_id: 55,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(dst_port),
            imported_state: None,
        })
        .expect("attach_moved_sandbox");
    assert_eq!(move_in.sandbox_ipv6, sb_ip);
    assert_eq!(move_in.delivered_buffered_frames, 1);

    let delivered = recv_one(&dst_warden).expect("buffered frame delivered to attached warden");
    assert_eq!(delivered.payload, syn);
    assert_eq!(delivered.header.flags, NicFrameFlags::NORMAL);

    // Peer recorded during Case B routes replies immediately without needing any fallback.
    let syn_ack = build_ipv6_tcp_packet(
        sb_ip,
        e1,
        8080,
        41000,
        10,
        2,
        tcp_flags::SYN | tcp_flags::ACK,
        65535,
        &[],
    );
    dst_warden
        .tx_send(NicFrame::new_ip(syn_ack.clone()))
        .unwrap();
    let mut got_reply = None;
    poll_until(
        "reply delivered via peer learned in Case B",
        &sw_dst,
        || {
            got_reply = edge.try_recv();
            got_reply.is_some()
        },
    );
    let (hdr, payload) = got_reply.unwrap();
    assert_eq!(hdr.msg_type, TunnelMessageType::Data);
    assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
    assert_eq!(payload, syn_ack);
    assert_eq!(sw_dst.stats().edge_ingress_reply_forwarded, 1);
    assert_eq!(sw_dst.stats().edge_ingress_reply_fallback_sends, 0);
}

#[test]
fn edge_ingress_during_move_out_notifies_moved_without_forwarding() {
    let edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));

    let mut src_cfg = SwitchConfig::new(1, REGION, INTER_KEY, POLICY_KEY);
    src_cfg.tunnel_crypto = tunnel_crypto();
    src_cfg.authenticated_edges.insert(edge.addr);
    let grace_ms = src_cfg.straggler_grace_ms;
    let sw_src = spawn_switch_with_config(src_cfg, Arc::clone(&clock));

    let mut dst_cfg = SwitchConfig::new(2, REGION, INTER_KEY, POLICY_KEY);
    dst_cfg.tunnel_crypto = tunnel_crypto();
    dst_cfg.authenticated_edges.insert(edge.addr);
    let sw_dst = spawn_switch_with_config(dst_cfg, Arc::clone(&clock));

    let job_id = JobId::new(1, 302);
    let (sb_ip, _src_warden) = register_sandbox(
        &sw_src,
        job_id,
        55,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    sw_dst
        .prepare_move_in(
            job_id,
            PlacementEpoch(2),
            55,
            0,
            MeshSet::EMPTY,
            Some(sw_src.local_tunnel_addr()),
        )
        .expect("prepare_move_in");

    let move_out = sw_src
        .begin_move_out(
            job_id,
            0,
            sw_dst.worker_id(),
            sw_dst.local_tunnel_addr(),
            sw_dst.region_id(),
            PlacementEpoch(2),
        )
        .expect("begin_move_out");
    assert_eq!(move_out.drained_frames, 0);

    // Send an EDGE_INGRESS frame to the source switch while within straggler grace.
    let e1 = edge_ip(12);
    let syn = build_ipv6_tcp_packet(e1, sb_ip, 42000, 8080, 1, 0, tcp_flags::SYN, 65535, &[]);
    edge.send_frame(
        sw_src.local_tunnel_addr(),
        job_id,
        9999,
        PlacementEpoch(1),
        TunnelFlags::EDGE_INGRESS,
        &syn,
    );

    let mut got_moved = None;
    poll_until("Moved control frame sent back to edge", &sw_src, || {
        let _ = sw_dst.poll_once();
        if got_moved.is_none() {
            got_moved = edge.try_recv();
        }
        got_moved.is_some() && sw_src.stats().edge_ingress_moved_notified == 1
    });

    let (hdr, body) = got_moved.unwrap();
    assert_eq!(hdr.msg_type, TunnelMessageType::Moved);
    assert_eq!(hdr.job_id, job_id);
    assert_eq!(hdr.network_id, 55);
    assert_eq!(hdr.epoch, PlacementEpoch(2));
    let moved = MovedPayload::decode(&body).expect("decode MovedPayload");
    assert_eq!(moved.new_worker_id, sw_dst.worker_id());
    assert_eq!(moved.new_epoch, PlacementEpoch(2));
    assert_eq!(moved.new_region_id, sw_dst.region_id());
    assert_eq!(moved.new_worker_addr, sw_dst.local_tunnel_addr());

    assert_eq!(sw_src.stats().edge_ingress_moved_notified, 1);
    assert_eq!(sw_src.stats().moved_control_sent, 1);
    assert_eq!(sw_src.stats().move_out_stragglers_forwarded, 0);
    assert_eq!(sw_src.stats().edge_ingress_invalid_drops, 0);

    // Target switch must NOT receive any forwarded data frame for the EDGE_INGRESS packet.
    for _ in 0..10 {
        sw_dst.poll_once();
    }
    assert_eq!(sw_dst.stats().tunnel_rx_datagrams, 0);
    assert_eq!(sw_dst.stats().move_in_buffered_frames, 0);

    // Attaching the moved sandbox confirms zero frames were buffered on target.
    let (dst_port, _dst_warden) = InMemoryNicPort::pair(256);
    let move_in = sw_dst
        .attach_moved_sandbox(SandboxRegistration {
            job_id,
            tenant_id: 10,
            network_id: 55,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(dst_port),
            imported_state: Some(ImportedSandboxState::SealedToken(
                move_out.sealed_state_token,
            )),
        })
        .expect("attach_moved_sandbox");
    assert_eq!(move_in.delivered_buffered_frames, 0);

    // Once grace expires, EDGE_INGRESS to the old switch is silently dropped as unknown.
    clock.advance_ms(grace_ms + 1);
    edge.send_frame(
        sw_src.local_tunnel_addr(),
        job_id,
        55,
        PlacementEpoch(1),
        TunnelFlags::EDGE_INGRESS,
        &syn,
    );
    poll_until("post-grace invalid drop", &sw_src, || {
        sw_src.stats().edge_ingress_invalid_drops == 1
    });
    assert_eq!(sw_src.stats().moved_control_sent, 1);
    assert!(edge.try_recv().is_none());
}

#[test]
fn edge_ingress_reply_falls_back_to_authenticated_configured_edge() {
    // 1. Region-specific edge_addrs[region_id] in authenticated_edges is used as fallback.
    let region_edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));
    let mut cfg = SwitchConfig::new(1, REGION, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto = tunnel_crypto();
    cfg.edge_addrs.insert(REGION, region_edge.addr);
    cfg.authenticated_edges.insert(region_edge.addr);
    let sw = spawn_switch_with_config(cfg, Arc::clone(&clock));

    assert_unlearned_reply_reaches(&sw, &region_edge);

    // 2. default_edge_addr in authenticated_edges is used when edge_addrs has no entry for region_id.
    let default_edge = EdgePeer::bind();
    let mut cfg2 = SwitchConfig::new(2, REGION, INTER_KEY, POLICY_KEY);
    cfg2.tunnel_crypto = tunnel_crypto();
    cfg2.default_edge_addr = Some(default_edge.addr);
    cfg2.authenticated_edges.insert(default_edge.addr);
    let sw2 = spawn_switch_with_config(cfg2, clock);

    assert_unlearned_reply_reaches(&sw2, &default_edge);
}

#[test]
fn net_edge_listed_reply_address_receives_unlearned_replies() {
    let edge = EdgePeer::bind();
    let mut cfg = SwitchConfig::new(1, REGION, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto = tunnel_crypto();
    cfg.edge_ingress_reply_addr = Some(edge.addr);
    cfg.authenticated_edges.insert(edge.addr);
    let sw = spawn_switch_with_config(cfg, Arc::new(ManualClock::new(1_000)));
    assert_unlearned_reply_reaches(&sw, &edge);
}

#[test]
fn net_edge_reply_address_takes_precedence_over_regional_egress_edge() {
    let reply_edge = EdgePeer::bind();
    let region_edge = EdgePeer::bind();
    let mut cfg = SwitchConfig::new(1, REGION, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto = tunnel_crypto();
    cfg.edge_ingress_reply_addr = Some(reply_edge.addr);
    cfg.edge_addrs.insert(REGION, region_edge.addr);
    cfg.authenticated_edges
        .extend([region_edge.addr, reply_edge.addr]);
    let sw = spawn_switch_with_config(cfg, Arc::new(ManualClock::new(1_000)));
    assert_unlearned_reply_reaches(&sw, &reply_edge);
    let deadline = Instant::now() + Duration::from_millis(300);
    loop {
        sw.poll_once();
        assert!(
            reply_edge.try_recv().is_none() && region_edge.try_recv().is_none(),
            "expected no duplicate fallback or reply to the regional edge for 300 ms"
        );
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn assert_unlearned_reply_reaches(sw: &Switch, edge: &EdgePeer) {
    let job = JobId::new(1, 401);
    let (sb_ip, warden) = register_sandbox(
        sw,
        job,
        77,
        PlacementEpoch(2),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    let unlearned_edge = edge_ip(50);
    let reply = build_ipv6_tcp_packet(
        sb_ip,
        unlearned_edge,
        8080,
        50000,
        10,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        b"after-upgrade-segment",
    );
    warden.tx_send(NicFrame::new_ip(reply.clone())).unwrap();

    let mut got = None;
    poll_until("fallback reply to configured edge", sw, || {
        got = edge.try_recv();
        got.is_some()
    });
    let (hdr, payload) = got.unwrap();
    assert_eq!(hdr.msg_type, TunnelMessageType::Data);
    assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
    assert_eq!(hdr.job_id, job);
    assert_eq!(hdr.epoch, PlacementEpoch(2));
    assert_eq!(payload, reply);
    assert_eq!(sw.stats().edge_ingress_reply_forwarded, 1);
    assert_eq!(sw.stats().edge_ingress_reply_fallback_sends, 1);
    assert_eq!(sw.stats().edge_ingress_reply_unknown_peer_drops, 0);
}

#[test]
fn edge_ingress_reply_does_not_fall_back_to_unauthenticated_edge() {
    let edge = EdgePeer::bind();
    let mut cfg = SwitchConfig::new(1, REGION, INTER_KEY, POLICY_KEY);
    cfg.edge_addrs.insert(REGION, edge.addr);
    cfg.default_edge_addr = Some(edge.addr);
    assert_unauthenticated_fallback_dropped(cfg, edge);
}

#[test]
fn net_edge_unlisted_reply_address_is_dropped() {
    let edge = EdgePeer::bind();
    let mut cfg = SwitchConfig::new(1, REGION, INTER_KEY, POLICY_KEY);
    cfg.edge_ingress_reply_addr = Some(edge.addr);
    assert_unauthenticated_fallback_dropped(cfg, edge);
}

fn assert_unauthenticated_fallback_dropped(mut cfg: SwitchConfig, unauth_edge: EdgePeer) {
    let clock = Arc::new(ManualClock::new(1_000));
    cfg.tunnel_crypto = tunnel_crypto();
    let sw = spawn_switch_with_config(cfg, clock);

    let job = JobId::new(1, 402);
    let (sb_ip, warden) = register_sandbox(
        &sw,
        job,
        77,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    let reply = build_ipv6_tcp_packet(
        sb_ip,
        edge_ip(51),
        8080,
        50002,
        10,
        2,
        tcp_flags::ACK,
        65535,
        b"must-not-send",
    );
    warden.tx_send(NicFrame::new_ip(reply)).unwrap();
    poll_until("unauthenticated fallback dropped", &sw, || {
        sw.stats().edge_ingress_reply_unknown_peer_drops == 1
    });
    assert_eq!(sw.stats().edge_ingress_reply_forwarded, 0);
    assert_eq!(sw.stats().edge_ingress_reply_fallback_sends, 0);
    assert!(unauth_edge.try_recv().is_none());
}

#[test]
fn edge_ingress_reply_learned_peer_wins_over_configured_fallback() {
    let fallback_edge = EdgePeer::bind();
    let learned_edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(1_000));
    let mut cfg = SwitchConfig::new(1, REGION, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto = tunnel_crypto();
    cfg.edge_addrs.insert(REGION, fallback_edge.addr);
    cfg.authenticated_edges.insert(fallback_edge.addr);
    cfg.authenticated_edges.insert(learned_edge.addr);
    let sw = spawn_switch_with_config(cfg, clock);

    let job = JobId::new(1, 403);
    let (sb_ip, warden) = register_sandbox(
        &sw,
        job,
        77,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    // Teach switch e_learned -> learned_edge.addr via an inbound EDGE_INGRESS frame.
    let e_learned = edge_ip(60);
    let syn = build_ipv6_tcp_packet(
        e_learned,
        sb_ip,
        51000,
        8080,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    learned_edge.send_frame(
        sw.local_tunnel_addr(),
        job,
        77,
        PlacementEpoch(1),
        TunnelFlags::EDGE_INGRESS,
        &syn,
    );
    poll_until("learned_edge SYN delivered", &sw, || {
        recv_one(&warden).is_some()
    });

    // Reply to e_learned must go to learned_edge (not fallback_edge) and not count as fallback.
    let rep_learned = build_ipv6_tcp_packet(
        sb_ip,
        e_learned,
        8080,
        51000,
        10,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        b"to-learned",
    );
    warden
        .tx_send(NicFrame::new_ip(rep_learned.clone()))
        .unwrap();
    let mut got_learned = None;
    poll_until("reply to learned_edge", &sw, || {
        got_learned = learned_edge.try_recv();
        got_learned.is_some()
    });
    assert_eq!(got_learned.unwrap().1, rep_learned);
    assert!(fallback_edge.try_recv().is_none());
    assert_eq!(sw.stats().edge_ingress_reply_forwarded, 1);
    assert_eq!(sw.stats().edge_ingress_reply_fallback_sends, 0);

    // Reply to an unlearned address still falls back to fallback_edge.
    let rep_fallback = build_ipv6_tcp_packet(
        sb_ip,
        edge_ip(61),
        8080,
        51001,
        20,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        b"to-fallback",
    );
    warden
        .tx_send(NicFrame::new_ip(rep_fallback.clone()))
        .unwrap();
    let mut got_fallback = None;
    poll_until("reply to fallback_edge", &sw, || {
        got_fallback = fallback_edge.try_recv();
        got_fallback.is_some()
    });
    assert_eq!(got_fallback.unwrap().1, rep_fallback);
    assert!(learned_edge.try_recv().is_none());
    assert_eq!(sw.stats().edge_ingress_reply_forwarded, 2);
    assert_eq!(sw.stats().edge_ingress_reply_fallback_sends, 1);
}

fn moved_registration(
    job_id: JobId,
    epoch: PlacementEpoch,
    nic: Arc<dyn NicPort>,
) -> SandboxRegistration {
    SandboxRegistration {
        job_id,
        tenant_id: 10,
        network_id: 55,
        epoch,
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![],
        dedicated_ingress_ips: vec![],
        egress_policy: EgressPolicy::deny_all(),
        rate_limits: RateLimits::UNLIMITED,
        nic,
        imported_state: None,
    }
}

fn attach_job(sw: &Switch, job: JobId, expected_buffered: usize) -> WardenNicHandle {
    let (port, warden) = InMemoryNicPort::pair(32);
    let attached = sw
        .attach_moved_sandbox(moved_registration(job, PlacementEpoch(2), Arc::new(port)))
        .unwrap();
    assert_eq!(attached.delivered_buffered_frames, expected_buffered);
    warden
}

#[test]
fn edge_only_senders_are_scoped_to_job_and_attach_grace() {
    for flag in [
        TunnelFlags::DEDICATED_INGRESS,
        TunnelFlags::EGRESS_RETURN,
        TunnelFlags::CONTROL_ENDPOINT,
        TunnelFlags::EDGE_INGRESS,
    ] {
        let edge = EdgePeer::bind();
        let old = EdgePeer::bind();
        let other_old = EdgePeer::bind();
        let clock = Arc::new(ManualClock::new(0));
        let mut cfg = SwitchConfig::new(2, REGION, INTER_KEY, POLICY_KEY);
        cfg.tunnel_crypto = tunnel_crypto();
        cfg.authenticated_edges.insert(edge.addr);
        cfg.straggler_grace_ms = 10;
        let sw = spawn_switch_with_config(cfg, Arc::clone(&clock));
        let job = JobId::new(1, 20);
        let other = JobId::new(1, 21);
        let epoch = PlacementEpoch(2);
        for (id, addr) in [(job, old.addr), (other, other_old.addr)] {
            sw.prepare_move_in(id, epoch, 55, 0, MeshSet::EMPTY, Some(addr))
                .unwrap();
        }
        let dst = sw.address_config().sandbox_ipv6(job);
        let packet = build_ipv6_udp_packet(edge_ip(1), dst, 1000, 2000, b"sender test");
        let send = |peer: &EdgePeer| {
            let received = sw.stats().tunnel_rx_datagrams;
            peer.send_frame(sw.local_tunnel_addr(), job, 9999, epoch, flag, &packet);
            poll_until("receive sender's datagram", &sw, || {
                sw.stats().tunnel_rx_datagrams > received
            });
        };
        let drops = || {
            let stats = sw.stats();
            match flag {
                TunnelFlags::DEDICATED_INGRESS => stats.unauthenticated_dedicated_ingress_drops,
                TunnelFlags::EGRESS_RETURN => stats.unauthenticated_egress_return_drops,
                TunnelFlags::CONTROL_ENDPOINT => stats.unauthenticated_control_drops,
                TunnelFlags::EDGE_INGRESS => stats.edge_ingress_unauthenticated_drops,
                _ => unreachable!(),
            }
        };
        let assert_delivery = |warden: &WardenNicHandle| {
            let frame = recv_one(warden).expect("authorized frame");
            assert_eq!(frame.payload, packet);
            let mark = match flag {
                TunnelFlags::DEDICATED_INGRESS => NicFrameFlags::DEDICATED_INGRESS,
                TunnelFlags::CONTROL_ENDPOINT => NicFrameFlags::CONTROL_ENDPOINT,
                _ => NicFrameFlags::NORMAL,
            };
            assert_eq!(frame.header.flags, mark);
        };

        clock.advance_ms(100);
        send(&other_old);
        assert_eq!(
            drops(),
            1,
            "{flag:?} from another job's source while pending"
        );
        assert_eq!(sw.stats().move_in_buffered_frames, 0);
        send(&old);
        assert_eq!(sw.edge_ingress_peer_count(), 0);
        send(&edge);
        let warden = attach_job(&sw, job, 2);
        assert_delivery(&warden);
        assert_delivery(&warden);

        clock.advance_ms(9);
        send(&other_old);
        assert_eq!(
            drops(),
            2,
            "{flag:?} from another job's source after attach"
        );
        assert!(recv_one(&warden).is_none());
        send(&old);
        assert_delivery(&warden);

        clock.advance_ms(1);
        send(&old);
        assert_eq!(drops(), 3, "{flag:?} at the end of the grace");
        assert!(recv_one(&warden).is_none());
        send(&edge);
        assert_delivery(&warden);
        assert!(recv_one(&warden).is_none());
    }
}

#[test]
fn unflagged_edge_source_dropped_before_buffering_or_delivery() {
    let sender = EdgePeer::bind();
    let sw = spawn_switch(&[], Arc::new(ManualClock::new(0)));
    let job = JobId::new(1, 22);
    let epoch = PlacementEpoch(2);
    sw.prepare_move_in(job, epoch, 55, 0, MeshSet::EMPTY, None)
        .unwrap();
    let dst = sw.address_config().sandbox_ipv6(job);
    let forged = build_ipv6_udp_packet(edge_ip(1), dst, 1000, 2000, b"forged");
    let ordinary = build_ipv6_udp_packet(
        sw.address_config().sandbox_ipv6(JobId::new(1, 23)),
        dst,
        1000,
        2000,
        b"peer",
    );
    let send_pair = || {
        let received = sw.stats().tunnel_rx_datagrams;
        for packet in [&forged, &ordinary] {
            sender.send_frame(
                sw.local_tunnel_addr(),
                job,
                55,
                epoch,
                TunnelFlags::NONE,
                packet,
            );
        }
        poll_until("receive both plain datagrams", &sw, || {
            sw.stats().tunnel_rx_datagrams == received + 2
        });
    };
    send_pair();
    assert_eq!(sw.stats().unflagged_edge_ingress_source_drops, 1);
    let warden = attach_job(&sw, job, 1);
    assert_eq!(recv_one(&warden).unwrap().payload, ordinary);
    send_pair();
    assert_eq!(sw.stats().unflagged_edge_ingress_source_drops, 2);
    assert_eq!(recv_one(&warden).unwrap().payload, ordinary);
    assert!(recv_one(&warden).is_none());
}

#[test]
fn migration_source_edge_ingress_still_validates_packet_and_envelope() {
    let old = EdgePeer::bind();
    let sw = spawn_switch(&[], Arc::new(ManualClock::new(0)));
    let job = JobId::new(1, 24);
    let epoch = PlacementEpoch(2);
    sw.prepare_move_in(job, epoch, 55, 0, MeshSet::EMPTY, Some(old.addr))
        .unwrap();
    let dst = sw.address_config().sandbox_ipv6(job);
    let flag = TunnelFlags::EDGE_INGRESS;
    let cases = [
        (flag, REGION, Ipv6Addr::LOCALHOST),
        (flag.union(TunnelFlags::ENCRYPTED), REGION, dst),
        (flag, REGION + 1, dst),
        (flag.union(TunnelFlags::DEDICATED_INGRESS), REGION, dst),
    ];
    for (i, (flags, region, inner_dst)) in cases.into_iter().enumerate() {
        let packet = build_ipv6_udp_packet(edge_ip(1), inner_dst, 1000, 2000, b"invalid");
        let header = TunnelHeader::data(job, 55, epoch, region, REGION, flags, packet.len() as u32);
        old.send_header(sw.local_tunnel_addr(), header, &packet);
        poll_until("receive malformed forwarded packet", &sw, || {
            sw.stats().tunnel_rx_datagrams == i as u64 + 1
        });
        assert_eq!(sw.stats().edge_ingress_invalid_drops, i as u64 + 1);
    }
    assert_eq!(sw.edge_ingress_peer_count(), 0);
    assert!(recv_one(&attach_job(&sw, job, 0)).is_none());
}

#[test]
fn drained_edge_ingress_reaches_moved_sandbox_and_replies_to_first_edge() {
    let edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(0));
    let old = spawn_switch(&[edge.addr], Arc::clone(&clock));
    let mut cfg = SwitchConfig::new(2, REGION, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto = tunnel_crypto();
    cfg.edge_ingress_reply_addr = Some(edge.addr);
    cfg.authenticated_edges.insert(edge.addr);
    let target = spawn_switch_with_config(cfg, clock);
    let job = JobId::new(1, 25);
    let (dst, _old_warden) = register_sandbox(
        &old,
        job,
        55,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    let epoch = PlacementEpoch(2);
    target
        .prepare_move_in(
            job,
            epoch,
            55,
            0,
            MeshSet::EMPTY,
            Some(old.local_tunnel_addr()),
        )
        .unwrap();

    let src = edge_ip(2);
    let packet = build_ipv6_tcp_packet(src, dst, 1000, 8080, 1, 0, tcp_flags::SYN, 65535, &[]);
    edge.send_frame(
        old.local_tunnel_addr(),
        job,
        55,
        PlacementEpoch(1),
        TunnelFlags::EDGE_INGRESS,
        &packet,
    );
    poll_until("ingress queued at old worker", &old, || {
        old.stats().edge_ingress_delivered == 1
    });
    let drained = old
        .begin_move_out(
            job,
            0,
            target.worker_id(),
            target.local_tunnel_addr(),
            REGION,
            epoch,
        )
        .unwrap();
    assert_eq!(drained.drained_frames, 1);

    let warden = attach_job(&target, job, 0);
    poll_until("drained frame received", &target, || {
        target.stats().tunnel_rx_datagrams == 1
    });
    assert_eq!(target.stats().edge_ingress_delivered, 1);
    assert_eq!(recv_one(&warden).unwrap().payload, packet);
    assert_eq!(target.edge_ingress_peer_count(), 0);
    let reply = build_ipv6_tcp_packet(
        dst,
        src,
        8080,
        1000,
        10,
        2,
        tcp_flags::SYN | tcp_flags::ACK,
        65535,
        &[],
    );
    warden.tx_send(NicFrame::new_ip(reply.clone())).unwrap();
    let mut received = None;
    poll_until("first edge receives the reply", &target, || {
        received = edge.try_recv();
        received.is_some()
    });
    let (header, payload) = received.unwrap();
    assert!(header.flags.contains(TunnelFlags::EDGE_INGRESS));
    assert_eq!(header.job_id, job);
    assert_eq!(payload, reply);
    assert_eq!(target.stats().edge_ingress_reply_fallback_sends, 1);
}

// Make the work of writing an RX batch take one millisecond on the switch clock.
struct TickingNic {
    port: InMemoryNicPort,
    clock: Arc<ManualClock>,
}

impl NicPort for TickingNic {
    fn rx_enqueue_batch(&self, frames: &[NicFrame]) -> usize {
        let count = self.port.rx_enqueue_batch(frames);
        self.clock.advance_ms(1);
        count
    }

    fn tx_dequeue_batch(&self, out: &mut Vec<NicFrame>, max: usize) -> usize {
        self.port.tx_dequeue_batch(out, max)
    }

    fn rx_consumer_idx(&self) -> u64 {
        self.port.rx_consumer_idx()
    }

    fn rx_producer_idx(&self) -> u64 {
        self.port.rx_producer_idx()
    }

    fn publish_rx_consumer_idx(&self, idx: u64) {
        self.port.publish_rx_consumer_idx(idx)
    }

    fn drain_rx_from(&self, idx: u64) -> Vec<NicFrame> {
        self.port.drain_rx_from(idx)
    }
}

struct FifoTransport {
    peer: SocketAddr,
    incoming: Mutex<VecDeque<Vec<u8>>>,
}

impl TunnelTransport for FifoTransport {
    fn local_addr(&self) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, 0).into()
    }

    fn send_to(&self, _dst: SocketAddr, _datagram: &[u8]) -> Result<usize, TunnelError> {
        panic!("unexpected send during receive-batch test")
    }

    fn try_recv_from(&self, buf: &mut [u8]) -> Result<Option<(usize, SocketAddr)>, TunnelError> {
        Ok(self.incoming.lock().unwrap().pop_front().map(|datagram| {
            buf[..datagram.len()].copy_from_slice(&datagram);
            (datagram.len(), self.peer)
        }))
    }
}

#[test]
fn migration_grace_runs_from_install_to_each_frame_check() {
    let transport = Arc::new(FifoTransport {
        peer: ([127, 0, 0, 2], 0).into(),
        incoming: Mutex::default(),
    });
    let clock = Arc::new(ManualClock::new(99));
    let mut cfg = SwitchConfig::new(2, REGION, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto = tunnel_crypto();
    cfg.straggler_grace_ms = 10;
    let sw = switch_on_transport(cfg, Arc::clone(&clock), transport.clone());
    let job = JobId::new(1, 26);
    let epoch = PlacementEpoch(2);
    sw.prepare_move_in(job, epoch, 55, 0, MeshSet::EMPTY, Some(transport.peer))
        .unwrap();
    let crypto = tunnel_crypto();
    let nonce_gen = NonceGenerator::new();
    let enqueue = |body: &[u8]| {
        let packet = build_ipv6_udp_packet(
            edge_ip(1),
            sw.address_config().sandbox_ipv6(job),
            1,
            2,
            body,
        );
        let header = TunnelHeader::data(
            job,
            55,
            epoch,
            REGION,
            REGION,
            TunnelFlags::EGRESS_RETURN,
            packet.len() as u32,
        );
        let wire = encode_tunnel_datagram(header, &packet, &crypto, &nonce_gen).unwrap();
        transport.incoming.lock().unwrap().push_back(wire);
        packet
    };
    let buffered = enqueue(b"pending");
    assert_eq!(sw.poll_tunnel_rx(), 1);
    let (port, warden) = InMemoryNicPort::pair(32);
    let nic = TickingNic {
        port,
        clock: Arc::clone(&clock),
    };
    let attached = sw
        .attach_moved_sandbox(moved_registration(job, epoch, Arc::new(nic)))
        .unwrap();
    assert_eq!(attached.delivered_buffered_frames, 1);
    assert_eq!(recv_one(&warden).unwrap().payload, buffered);
    assert_eq!(clock.now_ms(), 100);

    // Both datagrams are queued in receive order. Delivering the first one
    // advances the clock to the deadline before the switch receives the second.
    clock.set_ms(109);
    let before = enqueue(b"before deadline");
    enqueue(b"at deadline");
    assert_eq!(sw.poll_tunnel_rx(), 2);
    assert_eq!(
        recv_one(&warden)
            .expect("grace starts at installation")
            .payload,
        before
    );
    assert!(
        recv_one(&warden).is_none(),
        "second receive is at the deadline"
    );
    assert_eq!(sw.stats().unauthenticated_egress_return_drops, 1);
    assert_eq!(clock.now_ms(), 110);
}

fn move_twice(
    edge: &EdgePeer,
    clock: &Arc<ManualClock>,
    job: JobId,
    spawn: impl Fn(SwitchConfig, Arc<ManualClock>) -> Switch,
) -> (Switch, Switch, Switch, WardenNicHandle) {
    let switch = |worker, grace| {
        let mut cfg = SwitchConfig::new(worker, REGION, INTER_KEY, POLICY_KEY);
        cfg.tunnel_crypto = tunnel_crypto();
        cfg.authenticated_edges.insert(edge.addr);
        cfg.straggler_grace_ms = grace;
        spawn(cfg, Arc::clone(clock))
    };
    // Keep A forwarding long enough to send the same straggler after B's grant expires.
    let a = switch(1, 30);
    let b = switch(2, 10);
    let c = switch(3, 10);
    register_sandbox(
        &a,
        job,
        55,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    let move_to = |from: &Switch, to: &Switch, epoch| {
        to.prepare_move_in(
            job,
            epoch,
            55,
            0,
            MeshSet::EMPTY,
            Some(from.local_tunnel_addr()),
        )
        .unwrap();
        from.begin_move_out(
            job,
            0,
            to.worker_id(),
            to.local_tunnel_addr(),
            REGION,
            epoch,
        )
        .unwrap();
    };
    move_to(&a, &b, PlacementEpoch(2));
    let _b_warden = attach_job(&b, job, 0);
    clock.advance_ms(5);
    let epoch = PlacementEpoch(3);
    move_to(&b, &c, epoch);
    let (port, warden) = InMemoryNicPort::pair(32);
    c.attach_moved_sandbox(moved_registration(job, epoch, Arc::new(port)))
        .unwrap();
    (a, b, c, warden)
}

#[test]
fn second_move_forwards_stragglers_only_during_original_grace() {
    for (flag, mark) in [
        (
            TunnelFlags::DEDICATED_INGRESS,
            NicFrameFlags::DEDICATED_INGRESS,
        ),
        (TunnelFlags::EGRESS_RETURN, NicFrameFlags::NORMAL),
        (
            TunnelFlags::CONTROL_ENDPOINT,
            NicFrameFlags::CONTROL_ENDPOINT,
        ),
    ] {
        let edge = EdgePeer::bind();
        let clock = Arc::new(ManualClock::new(100));
        let job = JobId::new(1, 27);
        let (a, b, c, warden) = move_twice(&edge, &clock, job, spawn_switch_with_config);

        let packet = build_ipv4_tcp_packet(
            Ipv4Addr::new(198, 51, 100, 1),
            Ipv4Addr::new(100, 64, 0, 2),
            1234,
            80,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        );
        let send_via_a = || {
            let forwarded = a.stats().move_out_stragglers_forwarded;
            let received = b.stats().tunnel_rx_datagrams;
            edge.send_frame(
                a.local_tunnel_addr(),
                job,
                55,
                PlacementEpoch(1),
                flag,
                &packet,
            );
            poll_until("A forwards to B", &a, || {
                a.stats().move_out_stragglers_forwarded == forwarded + 1
            });
            wait_for_rx(&b, received + 1);
        };
        let before = b.stats();
        clock.set_ms(109);
        send_via_a();
        assert_eq!(
            b.stats(),
            SwitchStats {
                tunnel_rx_datagrams: before.tunnel_rx_datagrams + 1,
                tunnel_tx_datagrams: before.tunnel_tx_datagrams + 2,
                moved_control_sent: before.moved_control_sent + 1,
                move_out_stragglers_forwarded: before.move_out_stragglers_forwarded + 1,
                ..before
            },
            "{flag:?} inside the grace"
        );
        wait_for_rx(&c, 1);
        let frame = recv_one(&warden).unwrap();
        assert_eq!(frame.payload, packet);
        assert_eq!(frame.header.flags, mark);
        assert!(recv_one(&warden).is_none());

        clock.set_ms(110);
        send_via_a();
        let after = b.stats();
        let drops = match flag {
            TunnelFlags::DEDICATED_INGRESS => after.unauthenticated_dedicated_ingress_drops,
            TunnelFlags::EGRESS_RETURN => after.unauthenticated_egress_return_drops,
            TunnelFlags::CONTROL_ENDPOINT => after.unauthenticated_control_drops,
            _ => unreachable!(),
        };
        assert_eq!(drops, 1, "{flag:?} at the original deadline");
        assert_eq!(
            after.move_out_stragglers_forwarded,
            before.move_out_stragglers_forwarded + 1
        );
        assert_eq!(c.poll_tunnel_rx(), 0);
        assert!(recv_one(&warden).is_none());
    }
}

// Linux epoll rejects a second registration of the same wake fd with EEXIST.
#[cfg(target_os = "linux")]
#[test]
fn failed_registration_preserves_straggler_forwarding() {
    use rvisor_worker_switch::{SharedMemNicPort, SwitchError};

    let edge = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(100));
    let job = JobId::new(1, 33);
    let other = JobId::new(1, 34);
    let (a, b, c, warden) = move_twice(&edge, &clock, job, spawn_switch_with_config);
    clock.set_ms(109);

    let (port, _owner) = SharedMemNicPort::pair().unwrap();
    let nic: Arc<dyn NicPort> = Arc::new(port);
    let epoch = PlacementEpoch(2);
    b.register_sandbox(moved_registration(other, epoch, Arc::clone(&nic)))
        .unwrap();
    let err = b
        .register_sandbox(moved_registration(job, epoch, nic))
        .unwrap_err();
    assert!(
        matches!(&err, SwitchError::Io(e) if e.raw_os_error() == Some(nix::libc::EEXIST)),
        "{err}"
    );
    assert_eq!(b.attached_sandbox_metadata(), vec![(other, vec![])]);

    let send = |to: &Switch, epoch, body: &[u8]| {
        let packet =
            build_ipv6_udp_packet(edge_ip(1), c.address_config().sandbox_ipv6(job), 1, 2, body);
        edge.send_frame(
            to.local_tunnel_addr(),
            job,
            55,
            epoch,
            TunnelFlags::CONTROL_ENDPOINT,
            &packet,
        );
        packet
    };
    for (count, first_hop, next_hop, first_epoch, body) in [
        (1, &b, &c, epoch, b"direct".as_slice()),
        (2, &a, &b, PlacementEpoch(1), b"via A".as_slice()),
    ] {
        let packet = send(first_hop, first_epoch, body);
        wait_for_rx(first_hop, 1);
        wait_for_rx(&b, count);
        let stats = b.stats();
        assert_eq!(stats.unauthenticated_control_drops, 0);
        assert_eq!(stats.move_out_stragglers_forwarded, count);
        assert_eq!(stats.moved_control_sent, count);
        wait_for_rx(&c, count);
        let frame = recv_one(&warden).unwrap();
        assert_eq!(frame.header.flags, NicFrameFlags::CONTROL_ENDPOINT);
        assert_eq!(frame.payload, packet);
        assert_eq!(c.stats().unauthenticated_control_drops, 0);

        let (hdr, payload) = edge.recv(first_hop);
        assert_eq!(hdr.msg_type, TunnelMessageType::Moved);
        assert_eq!(hdr.job_id, job);
        let moved = MovedPayload::decode(&payload).unwrap();
        assert_eq!(moved.new_worker_addr, next_hop.local_tunnel_addr());
        assert_eq!(moved.new_epoch, PlacementEpoch(first_epoch.0 + 1));
    }
    wait_for_rx(&a, 2);
    assert_eq!(a.stats().moved_control_received, 1);
    let location = a.cached_location(job).unwrap();
    assert_eq!(location.worker_addr, c.local_tunnel_addr());
    assert_eq!(location.epoch, PlacementEpoch(3));
    assert_eq!(a.stats().unauthenticated_control_drops, 0);

    // Closing the successful registration would expose any leftover route to C.
    register_sandbox(
        &b,
        job,
        55,
        PlacementEpoch(4),
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    b.close_and_unregister_sandbox(job).unwrap();
    send(&b, epoch, b"after close");
    wait_for_rx(&b, 3);
    assert_eq!(b.stats().move_out_stragglers_forwarded, 2, "after close");
}

#[cfg(target_os = "linux")]
#[test]
fn failed_attach_keeps_pending_move_in() {
    use rvisor_worker_switch::{SharedMemNicPort, SwitchError};

    let edge = EdgePeer::bind();
    let source_a = EdgePeer::bind();
    let source_c = EdgePeer::bind();
    let clock = Arc::new(ManualClock::new(100));
    let job = JobId::new(1, 35);
    let other = JobId::new(1, 36);
    // Keep a handle to A's and C's tunnel sockets to send from each worker at epoch 4.
    let (a, b, c, _warden_c) = move_twice(&edge, &clock, job, |cfg, clock| {
        let peer = match cfg.worker_id {
            1 => &source_a,
            3 => &source_c,
            _ => return spawn_switch_with_config(cfg, clock),
        };
        let transport = UdpTunnelTransport::from_socket(peer.sock.try_clone().unwrap()).unwrap();
        switch_on_transport(cfg, clock, Arc::new(transport))
    });
    let epoch = PlacementEpoch(4);
    b.prepare_move_in(
        job,
        epoch,
        55,
        0,
        MeshSet::EMPTY,
        Some(c.local_tunnel_addr()),
    )
    .unwrap();
    c.begin_move_out(job, 0, b.worker_id(), b.local_tunnel_addr(), REGION, epoch)
        .unwrap();
    let send = |source: &EdgePeer, body: &[u8]| {
        let received = b.stats().tunnel_rx_datagrams;
        source.send_frame(
            b.local_tunnel_addr(),
            job,
            55,
            epoch,
            TunnelFlags::CONTROL_ENDPOINT,
            body,
        );
        wait_for_rx(&b, received + 1);
    };
    send(&source_c, b"first");
    assert_eq!(b.stats().move_in_buffered_frames, 1);

    let (port, mut other_warden) = SharedMemNicPort::pair().unwrap();
    let nic: Arc<dyn NicPort> = Arc::new(port);
    b.register_sandbox(moved_registration(other, epoch, Arc::clone(&nic)))
        .unwrap();
    let before = b.stats();
    let err = b
        .attach_moved_sandbox(moved_registration(job, epoch, nic))
        .unwrap_err();
    assert!(
        matches!(&err, SwitchError::Io(e) if e.raw_os_error() == Some(nix::libc::EEXIST)),
        "{err}"
    );
    assert_eq!(other_warden.rx_recv_batch(&mut Vec::new(), 1).unwrap(), 0);
    assert_eq!(b.stats(), before);
    assert_eq!(b.attached_sandbox_metadata(), vec![(other, vec![])]);

    let reject_a = || {
        let before = b.stats();
        send(&source_a, b"former source");
        assert_eq!(
            b.stats(),
            SwitchStats {
                tunnel_rx_datagrams: before.tunnel_rx_datagrams + 1,
                unauthenticated_control_drops: before.unauthenticated_control_drops + 1,
                ..before
            }
        );
        assert_eq!(c.poll_tunnel_rx(), 0);
        assert_eq!(a.poll_tunnel_rx(), 0);
    };
    reject_a();
    send(&source_c, b"second");
    assert_eq!(b.stats().move_in_buffered_frames, 2);

    let (port, mut warden) = SharedMemNicPort::pair().unwrap();
    let summary = b
        .attach_moved_sandbox(moved_registration(job, epoch, Arc::new(port)))
        .unwrap();
    assert_eq!(summary.delivered_buffered_frames, 2);
    assert_eq!(
        b.stats().move_in_delivered_frames,
        before.move_in_delivered_frames + 2
    );
    let mut frames = Vec::new();
    assert_eq!(warden.rx_recv_batch(&mut frames, 3).unwrap(), 2);
    for (frame, payload) in frames.iter().zip([b"first".as_slice(), b"second"]) {
        assert_eq!(frame.header.flags, NicFrameFlags::CONTROL_ENDPOINT);
        assert_eq!(frame.payload, payload);
    }
    reject_a();
    assert_eq!(warden.rx_recv_batch(&mut frames, 1).unwrap(), 0);
    b.close_and_unregister_sandbox(job).unwrap();
    reject_a();
}

#[test]
fn forwarding_source_receives_moved_only_for_its_own_job() {
    let old = EdgePeer::bind();
    let target = EdgePeer::bind();
    let sw = spawn_switch(&[], Arc::new(ManualClock::new(100)));
    let job = JobId::new(1, 28);
    let other = JobId::new(1, 29);
    let epoch = PlacementEpoch(2);
    for (id, source) in [(job, Some(old.addr)), (other, None)] {
        sw.prepare_move_in(id, epoch, 55, 0, MeshSet::EMPTY, source)
            .unwrap();
        attach_job(&sw, id, 0);
        sw.begin_move_out(id, 0, 3, target.addr, REGION, PlacementEpoch(3))
            .unwrap();
    }
    let send = |id| {
        let received = sw.stats().tunnel_rx_datagrams;
        let packet = build_ipv6_udp_packet(
            edge_ip(2),
            sw.address_config().sandbox_ipv6(id),
            1,
            2,
            b"late",
        );
        old.send_frame(
            sw.local_tunnel_addr(),
            id,
            55,
            epoch,
            TunnelFlags::EDGE_INGRESS,
            &packet,
        );
        wait_for_rx(&sw, received + 1);
    };
    send(other);
    assert_eq!(sw.stats().edge_ingress_unauthenticated_drops, 1);
    assert!(old.try_recv().is_none());
    send(job);
    let (hdr, payload) = old.recv(&sw);
    assert_eq!(hdr.msg_type, TunnelMessageType::Moved);
    assert_eq!(hdr.job_id, job);
    assert_eq!(
        MovedPayload::decode(&payload).unwrap().new_worker_addr,
        target.addr
    );
    assert_eq!(sw.stats().edge_ingress_moved_notified, 1);
    assert_eq!(sw.stats().move_out_stragglers_forwarded, 0);
    assert!(target.try_recv().is_none());
}

#[test]
fn move_out_sets_edge_ingress_only_for_the_sandbox_destination() {
    let edge = EdgePeer::bind();
    let target = EdgePeer::bind();
    let sw = spawn_switch(&[edge.addr], Arc::new(ManualClock::new(0)));
    let job = JobId::new(1, 30);
    let epoch = PlacementEpoch(1);
    let (dst, _warden) = register_sandbox(&sw, job, 55, epoch, u64::MAX, RateLimits::UNLIMITED);
    let other = sw.address_config().sandbox_ipv6(JobId::new(1, 31));
    let packets = [other, dst].map(|ip| build_ipv6_udp_packet(edge_ip(1), ip, 1, 2, b"drain"));
    for packet in &packets {
        edge.send_frame(
            sw.local_tunnel_addr(),
            job,
            55,
            epoch,
            TunnelFlags::EGRESS_RETURN,
            packet,
        );
    }
    wait_for_rx(&sw, 2);
    let summary = sw
        .begin_move_out(job, 0, 2, target.addr, REGION, PlacementEpoch(2))
        .unwrap();
    assert_eq!(summary.drained_frames, 2);
    let drains = [target.recv(&sw), target.recv(&sw)];
    for (packet, is_edge_ingress) in packets.iter().zip([false, true]) {
        let (hdr, _) = drains
            .iter()
            .find(|(_, payload)| payload == packet)
            .expect("captured drain for destination");
        assert_eq!(hdr.msg_type, TunnelMessageType::Data);
        assert_eq!(
            hdr.flags.contains(TunnelFlags::EDGE_INGRESS),
            is_edge_ingress
        );
    }
}

#[test]
fn move_back_retires_old_forwarding_source() {
    // A and C are keyed tunnel peers. Keep B inside both grace periods throughout.
    let a = EdgePeer::bind();
    let c = EdgePeer::bind();
    let b = spawn_switch(&[], Arc::new(ManualClock::new(100)));
    let job = JobId::new(1, 32);
    let first = PlacementEpoch(2);
    let returned = PlacementEpoch(4);
    b.prepare_move_in(job, first, 55, 0, MeshSet::EMPTY, Some(a.addr))
        .unwrap();
    attach_job(&b, job, 0);
    b.begin_move_out(job, 0, 3, c.addr, REGION, PlacementEpoch(3))
        .unwrap();
    b.prepare_move_in(job, returned, 55, 0, MeshSet::EMPTY, Some(c.addr))
        .unwrap();
    let (port, warden) = InMemoryNicPort::pair(32);
    b.attach_moved_sandbox(moved_registration(job, returned, Arc::new(port)))
        .unwrap();

    let send_from_a = |epoch| {
        let received = b.stats().tunnel_rx_datagrams;
        a.send_frame(
            b.local_tunnel_addr(),
            job,
            55,
            epoch,
            TunnelFlags::CONTROL_ENDPOINT,
            b"old worker",
        );
        wait_for_rx(&b, received + 1);
    };
    send_from_a(returned);
    assert_eq!(b.stats().unauthenticated_control_drops, 1, "while attached");
    assert!(recv_one(&warden).is_none());

    b.close_and_unregister_sandbox(job).unwrap();
    send_from_a(first);
    let stats = b.stats();
    assert_eq!(stats.unauthenticated_control_drops, 2, "after close");
    assert_eq!(stats.move_out_stragglers_forwarded, 0);
    assert_eq!(stats.moved_control_sent, 0);
    assert!(c.try_recv().is_none());
    assert!(a.try_recv().is_none());
}
