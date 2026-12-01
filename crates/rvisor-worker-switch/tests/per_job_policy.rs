#![forbid(unsafe_code)]

//! End-to-end proof that two sandboxes of the same tenant and network on one `Switch`
//! enforce independent egress policies compiled from distinct `NetPolicySpec` v1 byte strings.

use std::net::Ipv4Addr;
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    CaptureEgressSink, CidrProto, CidrRule, EgressBlock, EgressSink, IPPROTO_ICMP,
    InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort, IpCidr, ManualClock,
    MockUpstreamResolver, NetPolicySpec, NicFrame, PortRange, RateLimits, RuleAction,
    SandboxRegistration, Switch, SwitchConfig, UdpTunnelTransport, WardenNicHandle,
    build_ipv4_tcp_packet, build_ipv4_udp_packet, decode_and_compile, internet_checksum,
    ipv4_header_checksum, tcp_flags,
};

const PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 42);
const TENANT_ID: u64 = 7;
const NETWORK_ID: u64 = 42;

fn tcp_syn(src_port: u16, dst: Ipv4Addr, dst_port: u16) -> Vec<u8> {
    build_ipv4_tcp_packet(
        PUBLIC_IP,
        dst,
        src_port,
        dst_port,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    )
}

fn udp_pkt(src_port: u16, dst: Ipv4Addr, dst_port: u16) -> Vec<u8> {
    build_ipv4_udp_packet(PUBLIC_IP, dst, src_port, dst_port, b"ping")
}

fn icmp_echo(echo_id: u16, dst: Ipv4Addr) -> Vec<u8> {
    let mut pkt = vec![0x45, 0, 0, 28, 0, 0, 0, 0, 64, IPPROTO_ICMP, 0, 0];
    pkt.extend_from_slice(&PUBLIC_IP.octets());
    pkt.extend_from_slice(&dst.octets());
    let [id_hi, id_lo] = echo_id.to_be_bytes();
    pkt.extend_from_slice(&[8, 0, 0, 0, id_hi, id_lo, 0, 1]);
    let ip_sum = ipv4_header_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&ip_sum.to_be_bytes());
    let icmp_sum = internet_checksum(&pkt[20..]);
    pkt[22..24].copy_from_slice(&icmp_sum.to_be_bytes());
    pkt
}

#[test]
fn two_sandboxes_same_tenant_and_network_enforce_distinct_policy_specs() {
    let sink = Arc::new(CaptureEgressSink::new());
    let switch = Switch::new(
        SwitchConfig::new(1, 1, [0x3c; 32], [0xa5; 32]),
        Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap()),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        Arc::new(ManualClock::new(1_000)),
        Some(Arc::clone(&sink) as Arc<dyn EgressSink>),
    )
    .unwrap();

    // Sandbox A: default deny, allow 203.0.113.0/24 TCP ports 443..=443.
    let spec_a_bytes = NetPolicySpec {
        default_action: RuleAction::Deny,
        allow_http_host_on_port_80: false,
        cidr_rules: vec![
            CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 443, hi: 443 }),
        ],
        domain_rules: Vec::new(),
    }
    .encode()
    .unwrap();

    // Sandbox B: default allow, deny 203.0.113.7/32.
    let spec_b_bytes = NetPolicySpec {
        default_action: RuleAction::Allow,
        allow_http_host_on_port_80: false,
        cidr_rules: vec![CidrRule::deny(IpCidr::v4(
            Ipv4Addr::new(203, 0, 113, 7),
            32,
        ))],
        domain_rules: Vec::new(),
    }
    .encode()
    .unwrap();

    // Sandbox C: default allow, deny 203.0.113.0/24 any ports 443..=443.
    let spec_c_bytes = NetPolicySpec {
        default_action: RuleAction::Allow,
        allow_http_host_on_port_80: false,
        cidr_rules: vec![
            CidrRule::deny(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                .with_proto(CidrProto::Any)
                .with_ports(PortRange { lo: 443, hi: 443 }),
        ],
        domain_rules: Vec::new(),
    }
    .encode()
    .unwrap();

    let register = |job_id: JobId, port_base: u16, spec_bytes: &[u8]| -> WardenNicHandle {
        let (port, warden) = InMemoryNicPort::pair(256);
        let policy = decode_and_compile(spec_bytes).unwrap();
        switch
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: TENANT_ID,
                network_id: NETWORK_ID,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![EgressBlock {
                    region_id: 1,
                    public_ipv4: PUBLIC_IP,
                    port_base,
                    port_len: 64,
                }],
                dedicated_ingress_ips: Vec::new(),
                egress_policy: policy,
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .unwrap();
        warden
    };

    let warden_a = register(JobId::new(1, 1), 10_000, &spec_a_bytes);
    let warden_b = register(JobId::new(1, 2), 10_100, &spec_b_bytes);
    let warden_c = register(JobId::new(1, 3), 400, &spec_c_bytes);

    let send = |warden: &WardenNicHandle, frame: Vec<u8>| -> usize {
        sink.take_all();
        warden.tx_send(NicFrame::new_ip(frame)).unwrap();
        switch.poll_once();
        sink.take_all().len()
    };

    let target_7 = Ipv4Addr::new(203, 0, 113, 7);
    let target_8 = Ipv4Addr::new(203, 0, 113, 8);

    // Sandbox A: 203.0.113.7:443 TCP allowed; :80 TCP, :443 UDP, and ICMP denied.
    assert_eq!(send(&warden_a, tcp_syn(10_001, target_7, 443)), 1);
    assert_eq!(switch.stats().egress_policy_drops, 0);

    assert_eq!(send(&warden_a, tcp_syn(10_002, target_7, 80)), 0);
    assert_eq!(switch.stats().egress_policy_drops, 1);

    assert_eq!(send(&warden_a, udp_pkt(10_003, target_7, 443)), 0);
    assert_eq!(switch.stats().egress_policy_drops, 2);

    assert_eq!(send(&warden_a, icmp_echo(10_004, target_7)), 0);
    assert_eq!(switch.stats().egress_policy_drops, 3);

    // Sandbox B: 203.0.113.7 denied; 203.0.113.8 allowed (both TCP and UDP).
    assert_eq!(send(&warden_b, tcp_syn(10_101, target_7, 443)), 0);
    assert_eq!(switch.stats().egress_policy_drops, 4);

    assert_eq!(send(&warden_b, udp_pkt(10_102, target_7, 53)), 0);
    assert_eq!(switch.stats().egress_policy_drops, 5);

    assert_eq!(send(&warden_b, tcp_syn(10_103, target_8, 443)), 1);
    assert_eq!(send(&warden_b, udp_pkt(10_104, target_8, 53)), 1);
    assert_eq!(switch.stats().egress_policy_drops, 5);

    // Sandbox C: port-range deny on any/443 does not match ICMP (even with echo_id 443),
    // while TCP 443 to 203.0.113.7 is denied.
    assert_eq!(send(&warden_c, icmp_echo(443, target_7)), 1);
    assert_eq!(switch.stats().egress_policy_drops, 5);

    assert_eq!(send(&warden_c, tcp_syn(401, target_7, 443)), 0);
    assert_eq!(switch.stats().egress_policy_drops, 6);

    // Metadata remains blocked even under B's default-allow spec, counted as a protected-range
    // drop before the sandbox policy runs.
    assert_eq!(switch.stats().egress_protected_range_drops, 0);
    assert_eq!(
        send(
            &warden_b,
            tcp_syn(10_105, Ipv4Addr::new(169, 254, 169, 254), 80)
        ),
        0
    );
    assert_eq!(switch.stats().egress_protected_range_drops, 1);
    assert_eq!(switch.stats().egress_policy_drops, 6);
}
