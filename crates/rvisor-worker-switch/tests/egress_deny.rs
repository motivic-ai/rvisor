#![forbid(unsafe_code)]

//! Destinations no tenant rule can allow (`SwitchConfig::egress_denied`, and the protected
//! metadata, link-local and loopback ranges): refused before the sandbox's policy, for every
//! way out, whatever the tenant allows or the DNS proxy taught it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    CaptureEgressSink, DNS_TYPE_A, DedicatedIngressIp, DeniedDestination, EgressBlock,
    EgressPolicy, EgressSink, InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort,
    IpCidr, ManualClock, MockUpstreamResolver, NicFrame, RateLimits, SandboxRegistration, Switch,
    SwitchConfig, UdpTunnelTransport, WardenNicHandle, build_dns_query, build_ipv4_tcp_packet,
    build_ipv4_udp_packet, build_ipv6_tcp_packet, ipv4_header_checksum, tcp_flags,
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

    // The entry names one port of one address: the rest of the range stays the tenant's call.
    assert_eq!(world.egress(&warden, syn(CONTROL, CONTROL_PORT + 1)), 1);
    assert_eq!(
        world.egress(&warden, syn(Ipv4Addr::new(10, 0, 0, 6), CONTROL_PORT)),
        1
    );
    assert_eq!(world.switch.stats().egress_denied_destination_drops, 2);
    assert_eq!(world.switch.stats().egress_policy_drops, 0);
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
