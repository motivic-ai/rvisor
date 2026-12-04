use std::io::{self, Read};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker::net::{NetConfig, StandbyWorkerNet, WorkerNet};
use rvisor_worker_switch::{
    DedicatedIngressIp, EgressPolicy, InMemoryNicPort, IpCidr, NicFrame, RateLimits,
    SandboxRegistration, SwitchStats, TunnelFlags, WardenNicHandle, build_ipv4_tcp_packet,
    build_ipv6_tcp_packet, decode_tunnel_datagram, tcp_flags,
};

use crate::harness::{
    EDGE_IP, TempDirGuard, attach_live_sandbox, edge_crypto, edge_socket, send_edge_syn, wait_until,
};

const EDGE_JOB: JobId = JobId::new(1, 99);
const REGION: u16 = 3;
const TEST_KEY: [u8; 32] = [42; 32];
const LOCAL_IP: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);

fn edge_worker(edges: &[&UdpSocket], policy: EgressPolicy) -> (WorkerNet, WardenNicHandle) {
    let cfg = NetConfig {
        edge_addrs: edges
            .iter()
            .map(|edge| edge.local_addr().unwrap())
            .collect(),
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&cfg, 1, REGION, TEST_KEY).unwrap();
    let (port, nic) = InMemoryNicPort::pair_default();
    net.switch()
        .register_sandbox(SandboxRegistration {
            job_id: EDGE_JOB,
            tenant_id: 42,
            network_id: 42,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![DedicatedIngressIp {
                region_id: REGION,
                ip: LOCAL_IP.into(),
            }],
            egress_policy: policy,
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .unwrap();
    (net, nic)
}

fn send_and_check_edge_reply(net: &WorkerNet, nic: &WardenNicHandle, edge: &UdpSocket) {
    let reply = build_ipv6_tcp_packet(
        net.sandbox_ipv6(EDGE_JOB),
        EDGE_IP,
        8080,
        40000,
        10,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        b"reply",
    );
    nic.tx_send(NicFrame::new_ip(reply.clone())).unwrap();
    edge.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut buf = [0; 256];
    let (size, source) = edge.recv_from(&mut buf).expect("receive sandbox reply");
    assert_eq!(source, net.tunnel_addr());
    let (header, packet) =
        decode_tunnel_datagram(&buf[..size], REGION, &edge_crypto(TEST_KEY)).unwrap();
    assert!(header.flags.contains(TunnelFlags::AUTHENTICATED));
    assert!(header.flags.contains(TunnelFlags::EDGE_INGRESS));
    assert_eq!(header.job_id, EDGE_JOB);
    assert_eq!(packet, reply);
    assert!(wait_until(Duration::from_secs(5), || {
        net.switch().stats().edge_ingress_reply_forwarded == 1
    }));
}

fn assert_edge_is_quiet(edge: &UdpSocket, unexpected: &str) {
    edge.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    assert!(
        matches!(
            edge.recv(&mut [0; 1]),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
        ),
        "expected 300 ms without {unexpected}"
    );
}

fn assert_edge_ingress_dropped(
    edges: &[&UdpSocket],
    sender: &UdpSocket,
    dst_region: u16,
    key: [u8; 32],
    drops: fn(&SwitchStats) -> u64,
) {
    let (net, nic) = edge_worker(edges, EgressPolicy::deny_all());
    send_edge_syn(
        sender,
        &net,
        EDGE_JOB,
        dst_region,
        TunnelFlags::EDGE_INGRESS,
        key,
    );
    assert_ingress_drop(&net, &nic, drops);
}

fn assert_ingress_drop(net: &WorkerNet, nic: &WardenNicHandle, drops: fn(&SwitchStats) -> u64) {
    assert!(wait_until(Duration::from_secs(5), || {
        drops(&net.switch().stats()) == 1
    }));
    assert_eq!(net.switch().stats().edge_ingress_delivered, 0);
    assert_eq!(net.switch().edge_ingress_peer_count(), 0);
    assert_eq!(nic.rx_recv_batch(&mut Vec::new(), 1), 0);
}

#[test]
fn net_edge_rejects_own_bound_tunnel_address() {
    let edge = edge_socket();
    let mut cfg = NetConfig {
        edge_addrs: vec![edge.local_addr().unwrap()],
        ..NetConfig::default()
    };
    let bound = WorkerNet::bind(&cfg).unwrap();
    let addr = bound.tunnel_addr();
    cfg.edge_addrs.push(addr);
    let err = bound
        .start(&cfg, 1, REGION, TEST_KEY)
        .err()
        .expect("own edge accepted");
    assert!(
        err.to_string()
            .contains(&format!("--net-edge value `{addr}`")),
        "{err}"
    );

    cfg.edge_addrs.pop();
    let bound = WorkerNet::bind(&cfg).unwrap();
    assert_ne!(bound.tunnel_addr().port(), cfg.edge_addrs[0].port());
    bound.start(&cfg, 1, REGION, TEST_KEY).unwrap();
}

#[test]
fn net_edge_rejects_plain_ipv4_address_of_mapped_tunnel() {
    let mut cfg = NetConfig {
        tunnel_bind: "[::ffff:127.0.0.1]:0".parse().unwrap(),
        ..NetConfig::default()
    };
    let bound = WorkerNet::bind(&cfg).expect("bind IPv4-mapped loopback tunnel");
    let edge = (Ipv4Addr::LOCALHOST, bound.tunnel_addr().port()).into();
    cfg.edge_addrs.push(edge);
    let err = bound
        .start(&cfg, 1, REGION, TEST_KEY)
        .err()
        .expect("own edge accepted in plain IPv4 form");
    assert!(
        err.to_string().contains(&format!(
            "--net-edge value `{edge}` matches the serving tunnel address"
        )),
        "{err}"
    );
}

#[test]
fn net_edge_delivers_from_another_host_on_the_tunnel_port() {
    let mut cfg = NetConfig::default();
    let (bound, edge) = (0..8)
        .find_map(|_| {
            let bound = WorkerNet::bind(&cfg).unwrap();
            match UdpSocket::bind(("127.0.0.2", bound.tunnel_addr().port())) {
                Ok(edge) => Some((bound, edge)),
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => None,
                Err(e) => panic!("bind loopback edge: {e}"),
            }
        })
        .expect("no free shared port for worker and edge in eight attempts");
    cfg.edge_addrs.push(edge.local_addr().unwrap());
    let net = bound.start(&cfg, 1, REGION, TEST_KEY).unwrap();
    let tmp = TempDirGuard::new("same-port-edge");
    let sandbox = attach_live_sandbox(
        &net,
        tmp.path(),
        EDGE_JOB,
        PlacementEpoch(1),
        Instant::now() + Duration::from_secs(60),
        None,
    );
    let rx_before = sandbox.pump.stats().rx_frames;
    send_edge_syn(
        &edge,
        &net,
        EDGE_JOB,
        REGION,
        TunnelFlags::EDGE_INGRESS,
        TEST_KEY,
    );
    assert!(wait_until(Duration::from_secs(5), || {
        sandbox.pump.stats().rx_frames == rx_before + 1
    }));
}

#[test]
fn net_edge_rejects_own_inherited_tunnel_address_and_active_keeps_forwarding() {
    let tmp = TempDirGuard::new("own-edge");
    let edge = edge_socket();
    let mut cfg = NetConfig {
        edge_addrs: vec![edge.local_addr().unwrap()],
        ..NetConfig::default()
    };
    let active = WorkerNet::start(&cfg, 1, REGION, TEST_KEY).unwrap();
    let sandbox = attach_live_sandbox(
        &active,
        tmp.path(),
        EDGE_JOB,
        PlacementEpoch(1),
        Instant::now() + Duration::from_secs(60),
        None,
    );

    let addr = active.tunnel_addr();
    cfg.edge_addrs.push(addr);
    let (tx, mut rx) = UnixStream::pair().unwrap();
    active.prepare_live_upgrade(&tx).unwrap();
    let err = StandbyWorkerNet::prepare_from_peer(&cfg, 1, REGION, TEST_KEY, &rx)
        .err()
        .expect("own edge accepted during prepare");
    assert!(
        err.to_string()
            .contains(&format!("--net-edge value `{addr}`")),
        "{err}"
    );
    rx.set_nonblocking(true).unwrap();
    assert_eq!(rx.read(&mut [0]).expect("NIC bundle must remain unread"), 1);

    let rx_before = sandbox.pump.stats().rx_frames;
    send_edge_syn(
        &edge,
        &active,
        EDGE_JOB,
        REGION,
        TunnelFlags::EDGE_INGRESS,
        TEST_KEY,
    );
    assert!(wait_until(Duration::from_secs(5), || {
        active.switch().stats().edge_ingress_delivered == 1
            && sandbox.pump.stats().rx_frames == rx_before + 1
    }));
}

#[test]
fn net_edge_delivers_signed_ingress_and_returns_signed_reply_to_sender() {
    let first = edge_socket();
    let sender = edge_socket();
    let (net, nic) = edge_worker(&[&first, &sender], EgressPolicy::deny_all());
    let syn = send_edge_syn(
        &sender,
        &net,
        EDGE_JOB,
        REGION,
        TunnelFlags::EDGE_INGRESS,
        TEST_KEY,
    );
    let mut frames = Vec::new();
    assert!(wait_until(Duration::from_secs(5), || {
        nic.rx_recv_batch(&mut frames, 1) == 1
    }));
    assert_eq!(net.switch().stats().edge_ingress_delivered, 1);
    assert_eq!(frames[0].payload, syn);
    send_and_check_edge_reply(&net, &nic, &sender);
    assert_eq!(net.switch().stats().edge_ingress_reply_fallback_sends, 0);
}

#[test]
fn net_edge_drops_signed_ingress_from_unlisted_sender() {
    assert_edge_ingress_dropped(&[&edge_socket()], &edge_socket(), REGION, TEST_KEY, |s| {
        s.edge_ingress_unauthenticated_drops
    });
}

#[test]
fn net_edge_drops_ingress_to_another_region_from_listed_sender() {
    let edge = edge_socket();
    assert_edge_ingress_dropped(&[&edge], &edge, REGION + 1, TEST_KEY, |s| {
        s.edge_ingress_invalid_drops
    });
}

#[test]
fn net_edge_drops_aead_ingress_from_listed_sender() {
    let edge = edge_socket();
    let (net, nic) = edge_worker(&[&edge], EgressPolicy::deny_all());
    send_edge_syn(
        &edge,
        &net,
        EDGE_JOB,
        REGION,
        TunnelFlags::EDGE_INGRESS.union(TunnelFlags::ENCRYPTED),
        TEST_KEY,
    );
    assert_ingress_drop(&net, &nic, |s| s.edge_ingress_invalid_drops);
}

#[test]
fn net_edge_drops_bad_mac_from_listed_sender() {
    let edge = edge_socket();
    assert_edge_ingress_dropped(&[&edge], &edge, REGION, [13; 32], |s| s.crypto_auth_drops);
}

#[test]
fn net_edge_drops_signed_ingress_when_no_edges_are_configured() {
    assert_edge_ingress_dropped(&[], &edge_socket(), REGION, TEST_KEY, |s| {
        s.edge_ingress_unauthenticated_drops
    });
}

#[test]
fn net_edge_unlearned_reply_goes_to_first_listed_edge() {
    let first = edge_socket();
    let second = edge_socket();
    let (net, nic) = edge_worker(&[&first, &second], EgressPolicy::deny_all());
    send_and_check_edge_reply(&net, &nic, &first);
    assert_eq!(net.switch().stats().edge_ingress_reply_fallback_sends, 1);
    assert_edge_is_quiet(&first, "a second fallback reply at the first edge");
    assert_edge_is_quiet(&second, "a fallback reply at the second edge");
}

#[test]
fn net_edge_does_not_tunnel_allowed_outbound_traffic_without_an_uplink() {
    let first = edge_socket();
    let second = edge_socket();
    let dst = Ipv4Addr::new(8, 8, 8, 8);
    let (net, nic) = edge_worker(
        &[&first, &second],
        EgressPolicy::allow_cidrs(vec![IpCidr::v4(dst, 32)]),
    );
    let syn = build_ipv4_tcp_packet(LOCAL_IP, dst, 40000, 443, 1, 0, tcp_flags::SYN, 65535, &[]);
    let before = net.switch().stats();
    nic.tx_send(NicFrame::new_ip(syn)).unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        net.switch().stats().egress_forwarded_datagrams == 1
    }));
    assert_eq!(
        net.switch().stats().egress_no_route_drops,
        before.egress_no_route_drops + 1
    );
    assert_edge_is_quiet(&first, "outbound traffic at the first edge");
    assert_edge_is_quiet(&second, "outbound traffic at the second edge");
    assert_eq!(
        net.switch().stats().tunnel_tx_datagrams,
        before.tunnel_tx_datagrams
    );
}
