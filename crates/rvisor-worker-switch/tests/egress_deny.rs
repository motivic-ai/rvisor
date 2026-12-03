#![forbid(unsafe_code)]

//! Destinations no tenant rule can allow (`SwitchConfig::egress_denied`, and the protected
//! metadata, link-local and loopback ranges): refused before the sandbox's policy, for every
//! way out, whatever the tenant allows or the DNS proxy taught it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    CaptureEgressSink, DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_CNAME, DNS_TYPE_MX, DNS_TYPE_OPT,
    DNS_TYPE_PTR, DNS_TYPE_SOA, DedicatedIngressIp, DeniedDestination, DnsMessage, DnsQuestion,
    DnsRecord, DomainRule, EDNS0_UDP_PAYLOAD_SIZE, EgressBlock, EgressPolicy, EgressSink,
    InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort, IpCidr, ManualClock,
    MockUpstreamResolver, NicFrame, RCODE_FORMERR, RCODE_NOERROR, RCODE_NXDOMAIN, RCODE_SERVFAIL,
    RateLimits, SandboxRegistration, Switch, SwitchConfig, TransportMeta, UdpTunnelTransport,
    WardenNicHandle, build_dns_query, build_ipv4_tcp_packet, build_ipv4_udp_packet,
    build_ipv6_tcp_packet, encode_dns_name, ipv4_header_checksum, parse_ip_packet, tcp_flags,
};

const PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 42);
const DEDICATED_V4: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 99);
const DEDICATED_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x99);
/// Stands in for a worker's `--listen` address.
const CONTROL: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 5);
const CONTROL_PORT: u16 = 7000;

struct World {
    switch: Switch,
    sink: Arc<CaptureEgressSink>,
    upstream: Arc<MockUpstreamResolver>,
}

impl World {
    fn new(configure: impl FnOnce(&mut SwitchConfig)) -> Self {
        let mut cfg = SwitchConfig::new(1, 1, [0x3c; 32], [0xa5; 32]);
        configure(&mut cfg);
        let sink = Arc::new(CaptureEgressSink::new());
        let upstream = Arc::new(MockUpstreamResolver::new());
        let switch = Switch::new(
            cfg,
            Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap()),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::clone(&upstream) as _,
            Arc::new(ManualClock::new(1_000)),
            Some(Arc::clone(&sink) as Arc<dyn EgressSink>),
        )
        .unwrap();
        Self {
            switch,
            sink,
            upstream,
        }
    }

    fn sandbox(&self, policy: EgressPolicy) -> (Ipv6Addr, WardenNicHandle) {
        let (port, warden) = InMemoryNicPort::pair(256);
        let ipv6 = self
            .switch
            .register_sandbox(SandboxRegistration {
                job_id: JobId::new(1, 1),
                tenant_id: 1,
                network_id: 10,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![EgressBlock {
                    region_id: 1,
                    public_ipv4: PUBLIC_IP,
                    port_base: 10_000,
                    port_len: 64,
                }],
                // A dedicated address is the sandbox's whole: its source check reads no port.
                dedicated_ingress_ips: vec![
                    DedicatedIngressIp {
                        region_id: 1,
                        ip: IpAddr::V4(DEDICATED_V4),
                    },
                    DedicatedIngressIp {
                        region_id: 1,
                        ip: IpAddr::V6(DEDICATED_V6),
                    },
                ],
                egress_policy: policy,
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .unwrap();
        (ipv6, warden)
    }

    /// Frames that left through the egress path after `send`.
    fn egress(&self, warden: &WardenNicHandle, frame: Vec<u8>) -> usize {
        self.sink.take_all();
        warden.tx_send(NicFrame::new_ip(frame)).unwrap();
        self.switch.poll_once();
        self.sink.take_all().len()
    }
}

fn syn(dst: Ipv4Addr, port: u16) -> Vec<u8> {
    build_ipv4_tcp_packet(
        PUBLIC_IP,
        dst,
        10_001,
        port,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    )
}

fn udp(dst: Ipv4Addr, port: u16) -> Vec<u8> {
    build_ipv4_udp_packet(PUBLIC_IP, dst, 10_002, port, b"x")
}

fn allow_everything() -> EgressPolicy {
    EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0)])
}

fn deny_control_port(cfg: &mut SwitchConfig) {
    cfg.deny_egress(SocketAddr::from((CONTROL, CONTROL_PORT)));
}

#[test]
fn allow_all_cannot_reach_a_denied_address_and_port_over_tcp_or_udp() {
    let world = World::new(deny_control_port);
    let (_, warden) = world.sandbox(allow_everything());

    assert_eq!(world.egress(&warden, syn(CONTROL, CONTROL_PORT)), 0);
    assert_eq!(world.egress(&warden, udp(CONTROL, CONTROL_PORT)), 0);
    assert_eq!(world.switch.stats().egress_denied_destination_drops, 2);

    let drops_before = world.switch.stats().egress_no_route_drops;
    // The entry names one port of one address: the rest of the range stays the tenant's call.
    assert_eq!(world.egress(&warden, syn(CONTROL, CONTROL_PORT + 1)), 1);
    assert_eq!(
        world.egress(&warden, syn(Ipv4Addr::new(10, 0, 0, 6), CONTROL_PORT)),
        1
    );
    assert_eq!(world.switch.stats().egress_denied_destination_drops, 2);
    assert_eq!(world.switch.stats().egress_policy_drops, 0);
    assert_eq!(world.switch.stats().egress_no_route_drops, drops_before);
}

#[test]
fn a_denied_range_covers_every_port_and_beats_a_specific_allow() {
    let world = World::new(|cfg| {
        cfg.deny_egress(IpCidr::v4(Ipv4Addr::new(10, 0, 0, 0), 24));
    });
    let (_, warden) = world.sandbox(EgressPolicy::allow_cidrs([IpCidr::v4(CONTROL, 32)]));

    assert_eq!(world.egress(&warden, syn(CONTROL, 22)), 0);
    assert_eq!(world.egress(&warden, udp(CONTROL, 53)), 0);
    assert_eq!(world.switch.stats().egress_denied_destination_drops, 2);
}

#[test]
fn a_name_that_resolves_to_a_denied_destination_does_not_open_it() {
    let world = World::new(deny_control_port);
    world.upstream.add_a("ctl.example.com", CONTROL, 300);
    let (_, warden) = world.sandbox(EgressPolicy::allow_domains(["ctl.example.com"]));

    // Through the switch's DNS proxy, so the policy learns the allowance.
    let addr = world.switch.address_config().clone();
    let query = build_dns_query(7, "ctl.example.com", DNS_TYPE_A);
    let dns = build_ipv4_udp_packet(addr.sandbox_local_ipv4, addr.dns_ipv4, 51_000, 53, &query);
    assert_eq!(world.egress(&warden, dns), 0);
    assert_eq!(world.switch.stats().dns_queries_handled, 1);

    assert_eq!(world.egress(&warden, syn(CONTROL, CONTROL_PORT)), 0);
    assert_eq!(world.switch.stats().egress_denied_destination_drops, 1);
}

#[test]
fn ipv4_mapped_ipv6_is_the_same_destination() {
    let world = World::new(deny_control_port);
    let (ipv6, warden) = world.sandbox(EgressPolicy::allow_cidrs([IpCidr::v6(
        Ipv6Addr::UNSPECIFIED,
        0,
    )]));
    let mapped = CONTROL.to_ipv6_mapped();
    let frame = build_ipv6_tcp_packet(
        ipv6,
        mapped,
        10_003,
        CONTROL_PORT,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    assert_eq!(world.egress(&warden, frame), 0);
    assert_eq!(world.switch.stats().egress_denied_destination_drops, 1);
}

#[test]
fn no_tenant_rule_opens_metadata_or_loopback() {
    let world = World::new(|_| {});
    // The most specific allow a tenant can write.
    let (_, warden) = world.sandbox(EgressPolicy::allow_cidrs([
        IpCidr::v4(Ipv4Addr::new(169, 254, 169, 254), 32),
        IpCidr::v4(Ipv4Addr::new(127, 0, 0, 1), 32),
    ]));
    assert_eq!(
        world.egress(&warden, syn(Ipv4Addr::new(169, 254, 169, 254), 80)),
        0
    );
    assert_eq!(
        world.egress(&warden, syn(Ipv4Addr::new(127, 0, 0, 1), 80)),
        0
    );
    assert_eq!(world.switch.stats().egress_protected_range_drops, 2);
}

#[test]
fn an_operator_can_open_a_protected_range() {
    let world = World::new(|cfg| {
        cfg.special_egress_allow
            .push(IpCidr::v4(Ipv4Addr::new(169, 254, 169, 254), 32));
    });
    let (_, warden) = world.sandbox(EgressPolicy::allow_cidrs([IpCidr::v4(
        Ipv4Addr::new(169, 254, 169, 254),
        32,
    )]));
    assert_eq!(
        world.egress(&warden, syn(Ipv4Addr::new(169, 254, 169, 254), 80)),
        1
    );
    // Still the tenant's policy that decides within it.
    assert_eq!(
        world.egress(&warden, syn(Ipv4Addr::new(169, 254, 1, 1), 80)),
        0
    );
}

#[test]
fn destinations_parse_from_flag_values() {
    let parse = |s: &str| s.parse::<DeniedDestination>().unwrap();
    assert_eq!(
        parse("10.0.0.5:7000"),
        DeniedDestination::from(SocketAddr::from((CONTROL, CONTROL_PORT)))
    );
    assert_eq!(
        parse("10.0.0.0/8"),
        DeniedDestination::from(IpCidr::v4(Ipv4Addr::new(10, 0, 0, 0), 8))
    );
    assert_eq!(parse("10.0.0.5").port(), None);
    assert_eq!(parse("[fd00::1]:7000").port(), Some(7000));
    assert_eq!(parse("::ffff:10.0.0.0/104"), parse("10.0.0.0/8"));
    assert!("not an address".parse::<DeniedDestination>().is_err());
}

/// Rewrite an IPv4 packet's total length, flags and fragment offset (in bytes) and its header
/// checksum.
fn refragment(mut pkt: Vec<u8>, len: usize, more: bool, offset: usize) -> Vec<u8> {
    pkt.truncate(len);
    pkt[2..4].copy_from_slice(&(len as u16).to_be_bytes());
    let field = (u16::from(more) << 13) | (offset / 8) as u16;
    pkt[6..8].copy_from_slice(&field.to_be_bytes());
    pkt[10..12].copy_from_slice(&[0, 0]);
    let sum = ipv4_header_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&sum.to_be_bytes());
    pkt
}

fn dedicated_syn(dst: Ipv4Addr, port: u16) -> Vec<u8> {
    build_ipv4_tcp_packet(
        DEDICATED_V4,
        dst,
        40_000,
        port,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    )
}

#[test]
fn a_port_entry_refuses_what_it_cannot_read_the_port_of() {
    let world = World::new(deny_control_port);
    let (_, warden) = world.sandbox(EgressPolicy::allow_cidrs([
        IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0),
        IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0),
    ]));

    // A first fragment with only the first 8 bytes of the TCP header (both ports on the wire),
    // and the fragment that follows it.
    let whole = dedicated_syn(CONTROL, CONTROL_PORT);
    let first = refragment(whole.clone(), 28, true, 0);
    let mut second = whole[..20].to_vec();
    second.extend_from_slice(&whole[28..40]);
    let second = refragment(second, 32, false, 8);
    // A SYN whose TCP header claims 60 bytes in a 20-byte segment.
    let mut long_header = dedicated_syn(CONTROL, CONTROL_PORT);
    long_header[32] = 0xf0;
    // An IPv6 SYN to the IPv4-mapped form behind an 8-byte hop-by-hop header.
    let mut hop = build_ipv6_tcp_packet(
        DEDICATED_V6,
        CONTROL.to_ipv6_mapped(),
        40_001,
        CONTROL_PORT,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    let payload_len = u16::from_be_bytes([hop[4], hop[5]]) + 8;
    hop[4..6].copy_from_slice(&payload_len.to_be_bytes());
    hop[6] = 0;
    hop.splice(40..40, [6u8, 0, 1, 4, 0, 0, 0, 0]);

    for (what, frame) in [
        ("whole SYN", whole),
        ("tiny first fragment", first),
        ("second fragment", second),
        ("TCP header longer than the segment", long_header),
        ("hop-by-hop header", hop),
    ] {
        assert_eq!(world.egress(&warden, frame), 0, "{what} left the switch");
    }
    assert_eq!(world.switch.stats().egress_denied_destination_drops, 5);

    // Readable and elsewhere still passes: another port, and ICMP (an echo to a control
    // address opens nothing).
    let other = build_ipv4_tcp_packet(
        DEDICATED_V4,
        CONTROL,
        40_002,
        CONTROL_PORT + 1,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    assert_eq!(world.egress(&warden, other), 1);
    let mut echo = vec![0x45, 0, 0, 28, 0, 0, 0, 0, 64, 1, 0, 0];
    echo.extend_from_slice(&DEDICATED_V4.octets());
    echo.extend_from_slice(&CONTROL.octets());
    echo.extend_from_slice(&[8, 0, 0xf7, 0xfe, 0, 1, 0, 0]);
    let sum = ipv4_header_checksum(&echo[..20]);
    echo[10..12].copy_from_slice(&sum.to_be_bytes());
    assert_eq!(world.egress(&warden, echo), 1);
    assert_eq!(world.switch.stats().egress_denied_destination_drops, 5);
}

#[test]
fn ipv6_forms_that_embed_an_ipv4_address_are_refused() {
    let world = World::new(deny_control_port);
    let (_, warden) = world.sandbox(EgressPolicy::allow_cidrs([IpCidr::v6(
        Ipv6Addr::UNSPECIFIED,
        0,
    )]));
    let syn6 = |dst: &str, port: u16| {
        let dst: Ipv6Addr = dst.parse().unwrap();
        build_ipv6_tcp_packet(
            DEDICATED_V6,
            dst,
            40_003,
            port,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        )
    };
    for (dst, port) in [
        ("::10.0.0.5", CONTROL_PORT),
        ("64:ff9b::10.0.0.5", CONTROL_PORT),
        ("64:ff9b:1::a00:5", CONTROL_PORT),
        ("2002:a00:5::1", CONTROL_PORT),
        ("64:ff9b::169.254.169.254", 80),
    ] {
        assert_eq!(world.egress(&warden, syn6(dst, port)), 0, "{dst}");
    }
    assert_eq!(world.switch.stats().egress_protected_range_drops, 5);
    // A public IPv6 destination is the tenant's call.
    assert_eq!(world.egress(&warden, syn6("2606:4700::1111", 443)), 1);
}

fn raw_dns_query_from_labels(id: u16, raw_labels: &[&[u8]], qtype: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    for label in raw_labels {
        out.push(label.len() as u8);
        out.extend_from_slice(label);
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    out
}

fn udp_dns_roundtrip_wire(
    world: &World,
    warden: &WardenNicHandle,
    src_port: u16,
    query_wire: &[u8],
) -> Vec<u8> {
    let addr = world.switch.address_config().clone();
    let pkt = build_ipv4_udp_packet(
        addr.sandbox_local_ipv4,
        addr.dns_ipv4,
        src_port,
        53,
        query_wire,
    );
    warden.tx_send(NicFrame::new_ip(pkt)).unwrap();
    world.switch.poll_once();
    let mut rx = Vec::new();
    warden.rx_recv_batch(&mut rx, 8);
    assert_eq!(rx.len(), 1, "expected 1 UDP/53 reply");
    let parsed = parse_ip_packet(&rx[0].payload).unwrap();
    let TransportMeta::Udp {
        src_port: 53,
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected UDP/53 reply");
    };
    rx[0].payload[payload_offset..payload_offset + payload_len].to_vec()
}

fn udp_dns_roundtrip(
    world: &World,
    warden: &WardenNicHandle,
    src_port: u16,
    query_wire: &[u8],
) -> DnsMessage {
    let wire = udp_dns_roundtrip_wire(world, warden, src_port, query_wire);
    DnsMessage::parse(&wire).unwrap()
}

struct TcpDnsV4Client {
    client_ip: Ipv4Addr,
    dns_ip: Ipv4Addr,
    src_port: u16,
    client_seq: u32,
    server_seq: u32,
}

impl TcpDnsV4Client {
    fn open(world: &World, warden: &WardenNicHandle, src_port: u16) -> Self {
        let addr = world.switch.address_config().clone();
        let isn = 20_000u32;
        let syn = build_ipv4_tcp_packet(
            addr.sandbox_local_ipv4,
            addr.dns_ipv4,
            src_port,
            53,
            isn,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        );
        warden.tx_send(NicFrame::new_ip(syn)).unwrap();
        world.switch.poll_once();
        let mut rx = Vec::new();
        warden.rx_recv_batch(&mut rx, 8);
        assert_eq!(rx.len(), 1, "expected TCP/53 SYN-ACK");
        let parsed = parse_ip_packet(&rx[0].payload).unwrap();
        let TransportMeta::Tcp {
            src_port: 53,
            seq,
            ack,
            flags,
            ..
        } = parsed.transport
        else {
            panic!("expected TCP/53 SYN-ACK");
        };
        assert_eq!(
            flags & (tcp_flags::SYN | tcp_flags::ACK),
            tcp_flags::SYN | tcp_flags::ACK
        );
        assert_eq!(ack, isn.wrapping_add(1));
        Self {
            client_ip: addr.sandbox_local_ipv4,
            dns_ip: addr.dns_ipv4,
            src_port,
            client_seq: isn.wrapping_add(1),
            server_seq: seq.wrapping_add(1),
        }
    }

    fn send_segment_wires(
        &mut self,
        world: &World,
        warden: &WardenNicHandle,
        segment: &[u8],
    ) -> Vec<Vec<u8>> {
        let pkt = build_ipv4_tcp_packet(
            self.client_ip,
            self.dns_ip,
            self.src_port,
            53,
            self.client_seq,
            self.server_seq,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            segment,
        );
        self.client_seq = self.client_seq.wrapping_add(segment.len() as u32);
        warden.tx_send(NicFrame::new_ip(pkt)).unwrap();
        world.switch.poll_once();

        let mut rx = Vec::new();
        warden.rx_recv_batch(&mut rx, 16);
        let mut replies = Vec::with_capacity(rx.len());
        for frame in &rx {
            let parsed = parse_ip_packet(&frame.payload).unwrap();
            let TransportMeta::Tcp {
                src_port: 53,
                payload_offset,
                payload_len,
                ..
            } = parsed.transport
            else {
                panic!("expected TCP/53 reply");
            };
            let payload = &frame.payload[payload_offset..payload_offset + payload_len];
            self.server_seq = self.server_seq.wrapping_add(payload.len() as u32);
            let msg_len = u16::from_be_bytes([payload[0], payload[1]]) as usize;
            assert_eq!(payload.len(), 2 + msg_len);
            replies.push(payload[2..2 + msg_len].to_vec());
        }
        replies
    }

    fn send_segment(
        &mut self,
        world: &World,
        warden: &WardenNicHandle,
        segment: &[u8],
    ) -> Vec<DnsMessage> {
        self.send_segment_wires(world, warden, segment)
            .into_iter()
            .map(|w| DnsMessage::parse(&w).unwrap())
            .collect()
    }

    fn query_wire(
        &mut self,
        world: &World,
        warden: &WardenNicHandle,
        query_wire: &[u8],
    ) -> Vec<u8> {
        let mut framed = Vec::with_capacity(2 + query_wire.len());
        framed.extend_from_slice(&(query_wire.len() as u16).to_be_bytes());
        framed.extend_from_slice(query_wire);
        let mut replies = self.send_segment_wires(world, warden, &framed);
        assert_eq!(replies.len(), 1, "expected 1 TCP/53 reply");
        replies.remove(0)
    }

    fn query(&mut self, world: &World, warden: &WardenNicHandle, query_wire: &[u8]) -> DnsMessage {
        let wire = self.query_wire(world, warden, query_wire);
        DnsMessage::parse(&wire).unwrap()
    }
}

#[test]
fn dns_policy_name_match_enforced_over_udp_and_tcp() {
    let evil_ip = Ipv4Addr::new(203, 0, 113, 66);
    let good_ip = Ipv4Addr::new(203, 0, 113, 10);

    let make_world = || {
        let world = World::new(|_| {});
        world.upstream.add_a("evil.example.com", evil_ip, 60);
        world.upstream.add_a("good.example.com", good_ip, 60);
        let policy = EgressPolicy {
            domain_rules: vec![
                DomainRule::deny("evil.example.com"),
                DomainRule::allow("*.example.com"),
            ],
            ..EgressPolicy::deny_all()
        };
        let (_, warden) = world.sandbox(policy);
        (world, warden)
    };

    let build_cases = |base_id: u16| -> (Vec<(&'static str, Vec<u8>)>, Vec<u8>) {
        let refused = vec![
            (
                "leading_space",
                raw_dns_query_from_labels(
                    base_id,
                    &[b" ", b"evil", b"example", b"com"],
                    DNS_TYPE_A,
                ),
            ),
            (
                "leading_tab",
                raw_dns_query_from_labels(
                    base_id + 1,
                    &[b"\t", b"evil", b"example", b"com"],
                    DNS_TYPE_A,
                ),
            ),
            (
                "trailing_space",
                raw_dns_query_from_labels(
                    base_id + 2,
                    &[b"evil", b"example", b"com", b" "],
                    DNS_TYPE_A,
                ),
            ),
            (
                "leading_nbsp",
                raw_dns_query_from_labels(
                    base_id + 3,
                    &["\u{00a0}".as_bytes(), b"evil", b"example", b"com"],
                    DNS_TYPE_A,
                ),
            ),
            (
                "middle_space",
                raw_dns_query_from_labels(
                    base_id + 4,
                    &[b"evil", b" ", b"example", b"com"],
                    DNS_TYPE_A,
                ),
            ),
            (
                "two_questions_allowed_first",
                DnsMessage {
                    id: base_id + 5,
                    flags: 0x0100,
                    questions: vec![
                        DnsQuestion {
                            name: "good.example.com".into(),
                            qtype: DNS_TYPE_A,
                            qclass: DNS_CLASS_IN,
                        },
                        DnsQuestion {
                            name: "evil.example.com".into(),
                            qtype: DNS_TYPE_A,
                            qclass: DNS_CLASS_IN,
                        },
                    ],
                    answers: Vec::new(),
                    authorities: Vec::new(),
                    additional: Vec::new(),
                }
                .encode(),
            ),
            (
                "two_questions_denied_first",
                DnsMessage {
                    id: base_id + 6,
                    flags: 0x0100,
                    questions: vec![
                        DnsQuestion {
                            name: "evil.example.com".into(),
                            qtype: DNS_TYPE_A,
                            qclass: DNS_CLASS_IN,
                        },
                        DnsQuestion {
                            name: "good.example.com".into(),
                            qtype: DNS_TYPE_A,
                            qclass: DNS_CLASS_IN,
                        },
                    ],
                    answers: Vec::new(),
                    authorities: Vec::new(),
                    additional: Vec::new(),
                }
                .encode(),
            ),
            (
                "zero_questions",
                DnsMessage {
                    id: base_id + 7,
                    flags: 0x0100,
                    questions: Vec::new(),
                    answers: Vec::new(),
                    authorities: Vec::new(),
                    additional: Vec::new(),
                }
                .encode(),
            ),
        ];

        // Also test a bloated allowed query carrying sandbox answer/authority/additional + OPT
        // plus extra non-QR/non-Opcode flags (QR == 1 and non-QUERY opcodes are refused).
        let mut ns_rdata = Vec::new();
        encode_dns_name(&mut ns_rdata, "ns1.example.com");
        let bloated_good = DnsMessage {
            id: base_id + 8,
            flags: 0x07FF,
            questions: vec![DnsQuestion {
                name: "good.example.com".into(),
                qtype: DNS_TYPE_A,
                qclass: DNS_CLASS_IN,
            }],
            answers: vec![DnsRecord {
                name: "spoof.example.com".into(),
                rtype: DNS_TYPE_A,
                rclass: DNS_CLASS_IN,
                ttl: 60,
                rdata: evil_ip.octets().to_vec(),
            }],
            authorities: vec![DnsRecord {
                name: "example.com".into(),
                rtype: 2,
                rclass: DNS_CLASS_IN,
                ttl: 60,
                rdata: ns_rdata,
            }],
            additional: vec![
                DnsRecord {
                    name: "extra.example.com".into(),
                    rtype: DNS_TYPE_A,
                    rclass: DNS_CLASS_IN,
                    ttl: 60,
                    rdata: evil_ip.octets().to_vec(),
                },
                DnsRecord {
                    name: String::new(),
                    rtype: DNS_TYPE_OPT,
                    rclass: 4096,
                    ttl: 0x0000_8000,
                    rdata: b"junk".to_vec(),
                },
            ],
        }
        .encode();

        (refused, bloated_good)
    };

    let assert_rebuilt_good_wire = |wire: &[u8], expected_id: u16| {
        // 12 header + 18 `[4]good[7]example[3]com[0]` + 4 qtype/qclass + 11 OPT = 45 bytes.
        assert_eq!(wire.len(), 45);
        assert_eq!(u16::from_be_bytes([wire[0], wire[1]]), expected_id);
        assert_eq!(u16::from_be_bytes([wire[2], wire[3]]), 0x0100);
        assert_eq!(u16::from_be_bytes([wire[4], wire[5]]), 1);
        assert_eq!(u16::from_be_bytes([wire[6], wire[7]]), 0);
        assert_eq!(u16::from_be_bytes([wire[8], wire[9]]), 0);
        assert_eq!(u16::from_be_bytes([wire[10], wire[11]]), 1);
        let parsed = DnsMessage::parse(wire).unwrap();
        assert_eq!(parsed.questions[0].name, "good.example.com");
        assert_eq!(parsed.additional[0].rtype, DNS_TYPE_OPT);
        assert_eq!(parsed.additional[0].rclass, EDNS0_UDP_PAYLOAD_SIZE);
        assert_eq!(parsed.additional[0].ttl, 0);
        assert!(parsed.additional[0].rdata.is_empty());
    };

    // --- UDP/53 ---
    {
        let (world, warden) = make_world();
        let (refused, bloated_good) = build_cases(100);
        for (i, (label, wire)) in refused.iter().enumerate() {
            let resp = udp_dns_roundtrip(&world, &warden, 52_000 + i as u16, wire);
            assert_eq!(resp.rcode(), RCODE_FORMERR, "UDP/53 {label}");
            assert!(resp.answers.is_empty(), "UDP/53 {label}");
        }
        assert!(world.upstream.observed_queries().is_empty());
        assert!(world.upstream.observed_query_wires().is_empty());
        assert_eq!(world.egress(&warden, syn(evil_ip, 443)), 0);
        assert_eq!(world.egress(&warden, syn(good_ip, 443)), 0);

        let resp = udp_dns_roundtrip(&world, &warden, 52_100, &bloated_good);
        assert_eq!(resp.rcode(), RCODE_NOERROR);
        assert_eq!(resp.answers[0].rdata, good_ip.octets());
        assert_eq!(
            world.upstream.observed_queries(),
            vec![("good.example.com".to_owned(), DNS_TYPE_A)]
        );
        let wires = world.upstream.observed_query_wires();
        assert_eq!(wires.len(), 1);
        assert_rebuilt_good_wire(&wires[0], 108);

        // Egress policy learned only `good_ip`, never `evil_ip`.
        assert_eq!(world.egress(&warden, syn(evil_ip, 443)), 0);
        assert_eq!(world.egress(&warden, syn(good_ip, 443)), 1);
    }

    // --- TCP/53 ---
    {
        let (world, warden) = make_world();
        let (refused, bloated_good) = build_cases(200);
        let mut tcp = TcpDnsV4Client::open(&world, &warden, 53_000);
        for (label, wire) in &refused {
            let resp = tcp.query(&world, &warden, wire);
            assert_eq!(resp.rcode(), RCODE_FORMERR, "TCP/53 {label}");
            assert!(resp.answers.is_empty(), "TCP/53 {label}");
        }
        assert!(world.upstream.observed_queries().is_empty());
        assert!(world.upstream.observed_query_wires().is_empty());
        assert_eq!(world.egress(&warden, syn(evil_ip, 443)), 0);
        assert_eq!(world.egress(&warden, syn(good_ip, 443)), 0);

        let resp = tcp.query(&world, &warden, &bloated_good);
        assert_eq!(resp.rcode(), RCODE_NOERROR);
        assert_eq!(resp.answers[0].rdata, good_ip.octets());
        assert_eq!(
            world.upstream.observed_queries(),
            vec![("good.example.com".to_owned(), DNS_TYPE_A)]
        );
        let wires = world.upstream.observed_query_wires();
        assert_eq!(wires.len(), 1);
        assert_rebuilt_good_wire(&wires[0], 208);

        assert_eq!(world.egress(&warden, syn(evil_ip, 443)), 0);
        assert_eq!(world.egress(&warden, syn(good_ip, 443)), 1);
    }

    // --- TCP/53 pipelined `[refused][allowed]` in one segment ---
    {
        let (world, warden) = make_world();
        let mut tcp = TcpDnsV4Client::open(&world, &warden, 53_100);
        let refused_wire =
            raw_dns_query_from_labels(250, &[b" ", b"evil", b"example", b"com"], DNS_TYPE_A);
        let allowed_wire = build_dns_query(251, "good.example.com", DNS_TYPE_A);
        let mut pipelined = Vec::with_capacity(4 + refused_wire.len() + allowed_wire.len());
        pipelined.extend_from_slice(&(refused_wire.len() as u16).to_be_bytes());
        pipelined.extend_from_slice(&refused_wire);
        pipelined.extend_from_slice(&(allowed_wire.len() as u16).to_be_bytes());
        pipelined.extend_from_slice(&allowed_wire);

        let replies = tcp.send_segment(&world, &warden, &pipelined);
        assert_eq!(
            replies.len(),
            2,
            "expected 2 ordered replies for pipelined TCP/53 segment"
        );
        assert_eq!(replies[0].id, 250);
        assert_eq!(replies[0].rcode(), RCODE_FORMERR);
        assert!(replies[0].answers.is_empty());
        assert_eq!(replies[1].id, 251);
        assert_eq!(replies[1].rcode(), RCODE_NOERROR);
        assert_eq!(replies[1].answers[0].rdata, good_ip.octets());

        assert_eq!(
            world.upstream.observed_queries(),
            vec![("good.example.com".to_owned(), DNS_TYPE_A)]
        );
        let wires = world.upstream.observed_query_wires();
        assert_eq!(wires.len(), 1);
        assert_rebuilt_good_wire(&wires[0], 251);

        assert_eq!(world.egress(&warden, syn(evil_ip, 443)), 0);
        assert_eq!(world.egress(&warden, syn(good_ip, 443)), 1);
    }

    // --- TCP/53 allowed query split across two segments inside the question name ---
    {
        let (world, warden) = make_world();
        let mut tcp = TcpDnsV4Client::open(&world, &warden, 53_200);
        let allowed_wire = build_dns_query(260, "good.example.com", DNS_TYPE_A);
        let mut framed = Vec::with_capacity(2 + allowed_wire.len());
        framed.extend_from_slice(&(allowed_wire.len() as u16).to_be_bytes());
        framed.extend_from_slice(&allowed_wire);
        // Frame layout: 2-byte length + 12-byte DNS header + `[4]good[7]example[3]com[0]`.
        // Offset 22 splits right in the middle of the `example` label (offsets 14..32).
        let split_at = 22usize;
        assert_eq!(&framed[19..27], b"\x07example");

        let early_replies = tcp.send_segment(&world, &warden, &framed[..split_at]);
        assert!(
            early_replies.is_empty(),
            "partial TCP/53 segment must not produce a reply yet"
        );
        assert!(world.upstream.observed_queries().is_empty());

        let final_replies = tcp.send_segment(&world, &warden, &framed[split_at..]);
        assert_eq!(
            final_replies.len(),
            1,
            "completed split TCP/53 query must produce 1 reply"
        );
        assert_eq!(final_replies[0].id, 260);
        assert_eq!(final_replies[0].rcode(), RCODE_NOERROR);
        assert_eq!(final_replies[0].answers[0].rdata, good_ip.octets());

        assert_eq!(
            world.upstream.observed_queries(),
            vec![("good.example.com".to_owned(), DNS_TYPE_A)]
        );
        let wires = world.upstream.observed_query_wires();
        assert_eq!(wires.len(), 1);
        assert_rebuilt_good_wire(&wires[0], 260);

        assert_eq!(world.egress(&warden, syn(evil_ip, 443)), 0);
        assert_eq!(world.egress(&warden, syn(good_ip, 443)), 1);
    }
}

struct ParsedReplySummary {
    rcode: u16,
    answers: Vec<(String, u16, Vec<String>)>,
    authorities: Vec<(String, u16, Vec<String>)>,
}

/// Strictly parse an uncompressed DNS reply wire packet, rejecting any compression pointer
/// (`>= 0xc0`) in any question name, RR owner name, or covered RDATA name.
fn parse_uncompressed_reply_rdata_names(wire: &[u8]) -> ParsedReplySummary {
    fn read_uncompressed_name(buf: &[u8], cur: &mut usize, end: usize) -> String {
        let mut labels = Vec::new();
        loop {
            assert!(*cur < end, "truncated uncompressed name");
            let len = buf[*cur];
            assert_eq!(
                len & 0xc0,
                0,
                "sandbox reply must not contain a compression pointer or reserved label (0x{len:02x})"
            );
            *cur += 1;
            if len == 0 {
                break;
            }
            let l = len as usize;
            assert!(*cur + l <= end, "uncompressed label extends past bound");
            labels.push(
                std::str::from_utf8(&buf[*cur..*cur + l])
                    .unwrap()
                    .to_owned(),
            );
            *cur += l;
        }
        labels.join(".")
    }

    assert!(wire.len() >= 12);
    let flags = u16::from_be_bytes([wire[2], wire[3]]);
    let qdcount = u16::from_be_bytes([wire[4], wire[5]]) as usize;
    let ancount = u16::from_be_bytes([wire[6], wire[7]]) as usize;
    let nscount = u16::from_be_bytes([wire[8], wire[9]]) as usize;
    let arcount = u16::from_be_bytes([wire[10], wire[11]]) as usize;
    let mut cur = 12usize;
    for _ in 0..qdcount {
        let _ = read_uncompressed_name(wire, &mut cur, wire.len());
        cur += 4;
    }

    let parse_sec = |count: usize, cur: &mut usize| -> Vec<(String, u16, Vec<String>)> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let owner = read_uncompressed_name(wire, cur, wire.len());
            let rtype = u16::from_be_bytes([wire[*cur], wire[*cur + 1]]);
            let rdlen = u16::from_be_bytes([wire[*cur + 8], wire[*cur + 9]]) as usize;
            *cur += 10;
            let rstart = *cur;
            let rend = rstart + rdlen;
            let mut names = Vec::new();
            match rtype {
                DNS_TYPE_CNAME | DNS_TYPE_PTR => {
                    let mut rcur = rstart;
                    names.push(read_uncompressed_name(wire, &mut rcur, rend));
                    assert_eq!(rcur, rend);
                }
                DNS_TYPE_MX => {
                    let mut rcur = rstart + 2;
                    names.push(read_uncompressed_name(wire, &mut rcur, rend));
                    assert_eq!(rcur, rend);
                }
                DNS_TYPE_SOA => {
                    let mut rcur = rstart;
                    names.push(read_uncompressed_name(wire, &mut rcur, rend));
                    names.push(read_uncompressed_name(wire, &mut rcur, rend));
                    assert_eq!(rend - rcur, 20);
                }
                _ => {}
            }
            *cur = rend;
            out.push((owner, rtype, names));
        }
        out
    };

    let answers = parse_sec(ancount, &mut cur);
    let authorities = parse_sec(nscount, &mut cur);
    let _additional = parse_sec(arcount, &mut cur);
    assert_eq!(cur, wire.len(), "unexpected trailing bytes in reply");
    ParsedReplySummary {
        rcode: flags & 0x000f,
        answers,
        authorities,
    }
}

#[test]
fn compressed_rdata_names_relayed_over_udp_and_tcp() {
    let build_compressed_ptr_reply = |id: u16| -> Vec<u8> {
        let mut wire = Vec::new();
        wire.extend_from_slice(&id.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        wire.extend_from_slice(&2u16.to_be_bytes()); // ANCOUNT=2
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        let qname_off = wire.len();
        encode_dns_name(&mut wire, "1.2.0.192.in-addr.arpa");
        wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        // Answer 1: CNAME with compressed owner `0xc0 0x0c`
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_CNAME.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        let mut cname_target = Vec::new();
        encode_dns_name(&mut cname_target, "1.rev.example.com");
        wire.extend_from_slice(&(cname_target.len() as u16).to_be_bytes());
        let cname_off = wire.len();
        let rev_off = cname_off + 2;
        wire.extend_from_slice(&cname_target);
        // Answer 2: PTR whose RDATA is a pure compression pointer to `rev.example.com`
        wire.extend_from_slice(&(0xc000u16 | cname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&2u16.to_be_bytes());
        wire.extend_from_slice(&(0xc000u16 | rev_off as u16).to_be_bytes());
        wire
    };

    let build_compressed_nxdomain_soa_reply = |id: u16| -> Vec<u8> {
        let mut wire = Vec::new();
        wire.extend_from_slice(&id.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NXDOMAIN).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        wire.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
        wire.extend_from_slice(&1u16.to_be_bytes()); // NSCOUNT=1
        wire.extend_from_slice(&0u16.to_be_bytes());
        let qname_off = wire.len();
        encode_dns_name(&mut wire, "missing.example.com");
        let example_off = qname_off + 8;
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        // Authority 1: SOA with compressed owner, MNAME, and RNAME
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_SOA.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&300u32.to_be_bytes());
        let rdlen_pos = wire.len();
        wire.extend_from_slice(&0u16.to_be_bytes());
        let rstart = wire.len();
        wire.push(3);
        wire.extend_from_slice(b"ns1");
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());
        wire.push(10);
        wire.extend_from_slice(b"hostmaster");
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());
        wire.extend_from_slice(&[0u8; 20]);
        let rdlen = (wire.len() - rstart) as u16;
        wire[rdlen_pos..rdlen_pos + 2].copy_from_slice(&rdlen.to_be_bytes());
        wire
    };

    let malformed_ip = Ipv4Addr::new(203, 0, 113, 88);
    let build_malformed_ptr_with_valid_a = |id: u16| -> Vec<u8> {
        let mut wire = Vec::new();
        wire.extend_from_slice(&id.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&2u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        encode_dns_name(&mut wire, "badptr.example.com");
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        // Answer 1: valid A record (must NOT be learned)
        wire.extend_from_slice(&0xc00cu16.to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&4u16.to_be_bytes());
        wire.extend_from_slice(&malformed_ip.octets());
        // Answer 2: PTR with self-pointer loop
        wire.extend_from_slice(&0xc00cu16.to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&2u16.to_be_bytes());
        let self_off = wire.len();
        wire.extend_from_slice(&(0xc000u16 | self_off as u16).to_be_bytes());
        wire
    };

    let exact_ip = Ipv4Addr::new(203, 0, 113, 71);
    let decoy_ip = Ipv4Addr::new(203, 0, 113, 72);
    let build_space_cname_reply = |id: u16| -> Vec<u8> {
        let mut wire = Vec::new();
        wire.extend_from_slice(&id.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&3u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        encode_dns_name(&mut wire, "space.example.com");
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        // Answer 1: CNAME -> `" .target.cdn.net"`
        wire.extend_from_slice(&0xc00cu16.to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_CNAME.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        let mut target = Vec::new();
        encode_dns_name(&mut target, " .target.cdn.net");
        wire.extend_from_slice(&(target.len() as u16).to_be_bytes());
        let target_off = wire.len();
        let trimmed_off = target_off + 2;
        wire.extend_from_slice(&target);
        // Answer 2: IN A for `" .target.cdn.net"` -> exact_ip (MUST be learned)
        wire.extend_from_slice(&(0xc000u16 | target_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&4u16.to_be_bytes());
        wire.extend_from_slice(&exact_ip.octets());
        // Answer 3: IN A for trimmed `"target.cdn.net"` -> decoy_ip (must NOT be learned)
        wire.extend_from_slice(&(0xc000u16 | trimmed_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&4u16.to_be_bytes());
        wire.extend_from_slice(&decoy_ip.octets());
        wire
    };

    let make_world = || {
        let world = World::new(|_| {});
        let policy = EgressPolicy {
            domain_rules: vec![
                DomainRule::allow("*.in-addr.arpa"),
                DomainRule::allow("*.example.com"),
            ],
            ..EgressPolicy::deny_all()
        };
        let (_, warden) = world.sandbox(policy);
        (world, warden)
    };

    // --- UDP/53 ---
    {
        let (world, warden) = make_world();
        world.upstream.add_raw_response(
            "1.2.0.192.in-addr.arpa",
            DNS_TYPE_PTR,
            build_compressed_ptr_reply(301),
        );
        world.upstream.add_raw_response(
            "missing.example.com",
            DNS_TYPE_A,
            build_compressed_nxdomain_soa_reply(302),
        );
        world.upstream.add_raw_response(
            "badptr.example.com",
            DNS_TYPE_A,
            build_malformed_ptr_with_valid_a(303),
        );
        world.upstream.add_raw_response(
            "space.example.com",
            DNS_TYPE_A,
            build_space_cname_reply(304),
        );

        let ptr_wire = udp_dns_roundtrip_wire(
            &world,
            &warden,
            54_001,
            &build_dns_query(301, "1.2.0.192.in-addr.arpa", DNS_TYPE_PTR),
        );
        let ptr_reply = parse_uncompressed_reply_rdata_names(&ptr_wire);
        assert_eq!(ptr_reply.rcode, RCODE_NOERROR);
        assert_eq!(ptr_reply.answers[0].2, vec!["1.rev.example.com"]);
        assert_eq!(ptr_reply.answers[1].2, vec!["rev.example.com"]);

        let soa_wire = udp_dns_roundtrip_wire(
            &world,
            &warden,
            54_002,
            &build_dns_query(302, "missing.example.com", DNS_TYPE_A),
        );
        let soa_reply = parse_uncompressed_reply_rdata_names(&soa_wire);
        assert_eq!(soa_reply.rcode, RCODE_NXDOMAIN);
        assert!(soa_reply.answers.is_empty());
        assert_eq!(
            soa_reply.authorities[0].2,
            vec!["ns1.example.com", "hostmaster.example.com"]
        );

        let bad_wire = udp_dns_roundtrip_wire(
            &world,
            &warden,
            54_003,
            &build_dns_query(303, "badptr.example.com", DNS_TYPE_A),
        );
        let bad_msg = DnsMessage::parse(&bad_wire).unwrap();
        assert_eq!(bad_msg.rcode(), RCODE_SERVFAIL);
        assert!(bad_msg.answers.is_empty());
        assert_eq!(world.egress(&warden, syn(malformed_ip, 443)), 0);

        let space_wire = udp_dns_roundtrip_wire(
            &world,
            &warden,
            54_004,
            &build_dns_query(304, "space.example.com", DNS_TYPE_A),
        );
        let space_reply = parse_uncompressed_reply_rdata_names(&space_wire);
        assert_eq!(space_reply.rcode, RCODE_NOERROR);
        assert_eq!(space_reply.answers[0].2, vec![" .target.cdn.net"]);
        assert_eq!(world.egress(&warden, syn(exact_ip, 443)), 1);
        assert_eq!(world.egress(&warden, syn(decoy_ip, 443)), 0);
    }

    // --- TCP/53 ---
    {
        let (world, warden) = make_world();
        world.upstream.add_raw_response(
            "1.2.0.192.in-addr.arpa",
            DNS_TYPE_PTR,
            build_compressed_ptr_reply(401),
        );
        world.upstream.add_raw_response(
            "missing.example.com",
            DNS_TYPE_A,
            build_compressed_nxdomain_soa_reply(402),
        );
        world.upstream.add_raw_response(
            "badptr.example.com",
            DNS_TYPE_A,
            build_malformed_ptr_with_valid_a(403),
        );

        let mut tcp = TcpDnsV4Client::open(&world, &warden, 54_100);
        let ptr_wire = tcp.query_wire(
            &world,
            &warden,
            &build_dns_query(401, "1.2.0.192.in-addr.arpa", DNS_TYPE_PTR),
        );
        let ptr_reply = parse_uncompressed_reply_rdata_names(&ptr_wire);
        assert_eq!(ptr_reply.rcode, RCODE_NOERROR);
        assert_eq!(ptr_reply.answers[1].2, vec!["rev.example.com"]);

        let soa_wire = tcp.query_wire(
            &world,
            &warden,
            &build_dns_query(402, "missing.example.com", DNS_TYPE_A),
        );
        let soa_reply = parse_uncompressed_reply_rdata_names(&soa_wire);
        assert_eq!(soa_reply.rcode, RCODE_NXDOMAIN);
        assert!(soa_reply.answers.is_empty());
        assert_eq!(
            soa_reply.authorities[0].2,
            vec!["ns1.example.com", "hostmaster.example.com"]
        );

        let bad_wire = tcp.query_wire(
            &world,
            &warden,
            &build_dns_query(403, "badptr.example.com", DNS_TYPE_A),
        );
        let bad_msg = DnsMessage::parse(&bad_wire).unwrap();
        assert_eq!(bad_msg.rcode(), RCODE_SERVFAIL);
        assert!(bad_msg.answers.is_empty());
        assert_eq!(world.egress(&warden, syn(malformed_ip, 443)), 0);
    }
}
