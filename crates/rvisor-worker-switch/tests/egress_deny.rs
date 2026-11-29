#![forbid(unsafe_code)]

//! Destinations no tenant rule can allow (`SwitchConfig::egress_denied`, and the protected
//! metadata, link-local and loopback ranges): refused before the sandbox's policy, for every
//! way out, whatever the tenant allows or the DNS proxy taught it.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    CaptureEgressSink, DNS_TYPE_A, DeniedDestination, EgressBlock, EgressPolicy, EgressSink,
    InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort, IpCidr, ManualClock,
    MockUpstreamResolver, NicFrame, RateLimits, SandboxRegistration, Switch, SwitchConfig,
    UdpTunnelTransport, WardenNicHandle, build_dns_query, build_ipv4_tcp_packet,
    build_ipv4_udp_packet, build_ipv6_tcp_packet, tcp_flags,
};

const PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 42);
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
                dedicated_ingress_ips: vec![],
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
