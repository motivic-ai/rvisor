#![forbid(unsafe_code)]

//! Comprehensive acceptance test suite for Packages T7 (`rvisor-infra-edge`),
//! T10 (Egress Port-Block Allocator & Decision 7 Benchmark), and L10 (Cross-Region Hairpin Relay).
//!
//! Shared-machine isolation: every UDP and TCP listener binds `127.0.0.1:0`, and every
//! background server thread is stopped and joined via RAII drop guards.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_edge::control_stream::{
    ControlAuthToken, ControlRouterConfig, ControlStreamError, ControlStreamKind,
    ControlStreamRouter, DEFAULT_CONTROL_PREFIX_48, DEFAULT_MAX_REPLAY_BYTES,
    ResumableControlClient, WardenControlEndpoint, derive_control_ipv6,
    extract_sandbox_from_control_ipv6,
};
use rvisor_infra_edge::packet::{
    ICMP_CODE_FRAG_NEEDED, ICMP_DEST_UNREACHABLE, ICMP_ECHO_REPLY, ICMP_PARAM_PROBLEM,
    ICMP_TIME_EXCEEDED, IPPROTO_UDP, build_ipv4_icmp_echo, build_ipv4_icmp_error,
    build_ipv4_packet, build_ipv4_tcp_packet, build_ipv4_udp_packet, build_ipv6_packet,
};
use rvisor_infra_edge::port_blocks::{
    AllocationStrategy, AllocatorError, AllocatorPortBlockLookup, BenchmarkProfile, PoolConfig,
    PoolId, PortBlockAllocator, run_decision7_benchmark,
};
use rvisor_infra_edge::router::{
    DropReason, EdgeRouter, EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory, LocationLookup,
    LookupResult, RemoteRegionPeer, RouteAction, SandboxLocation,
};
use rvisor_infra_edge::sni_proxy::{
    ConsistentHashRing, GlbDecision, InMemorySniDirectory, PROXY_V2_SIGNATURE, ProxyNode,
    ProxyV2Command, ProxyV2Header, SniProxyConfig, SniProxyServer, SniTarget,
    build_tls_client_hello,
};
use rvisor_infra_edge::tunnel::{
    MovedPayload, TunnelFlags, TunnelHeader, TunnelMessageType, encode_data_frame_into,
    encode_moved_frame, encode_unknown_sandbox_frame,
};
use rvisor_infra_edge::{benchmark_router_throughput, benchmark_sni_proxy_overhead, run_cli};
use rvisor_protocol::{JobId, PlacementEpoch};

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

fn expect_no_udp(sock: &UdpSocket, wait: Duration) {
    sock.set_read_timeout(Some(wait)).unwrap();
    let mut buf = [0u8; 2048];
    let res = sock.recv_from(&mut buf);
    assert!(
        res.is_err(),
        "expected no UDP packet within {wait:?}, but received {:?}",
        res.map(|(n, _)| n)
    );
    sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
}

// ---------------------------------------------------------------------------
// 1. Stateless dedicated-IP ingress & port-block egress return over real UDP
// ---------------------------------------------------------------------------

#[test]
fn t7a_stateless_dedicated_ip_ingress_and_port_block_egress_return_over_udp() {
    let worker_sock = bind_udp_loopback();
    let worker_addr = worker_sock.local_addr().unwrap();
    let internet_sender = bind_udp_loopback();

    let dedicated_v4 = Ipv4Addr::new(198, 51, 100, 20);
    let dedicated_v6: Ipv6Addr = "2001:db8:cafe::10".parse().unwrap();
    let shared_egress_ip = Ipv4Addr::new(198, 51, 100, 1);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 55);

    let s_ded = JobId::new(1, 101);
    let s_egr = JobId::new(2, 202);

    // Wire real T10 PortBlockAllocator directly into T7a EdgeRouter!
    let allocator = Arc::new(RwLock::new(
        PortBlockAllocator::new(PoolConfig::default()).unwrap(),
    ));
    let grant = {
        let mut a = allocator.write().unwrap();
        a.register_address(PoolId::Shared, shared_egress_ip, 1)
            .unwrap();
        a.allocate_block(PoolId::Shared, s_egr, 1_000).unwrap()
    };

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_dedicated_ip(IpAddr::V4(dedicated_v4), LookupResult::Found(s_ded));
    dir.set_dedicated_ip(IpAddr::V6(dedicated_v6), LookupResult::Found(s_ded));
    dir.set_location(
        s_ded,
        LookupResult::Found(SandboxLocation {
            job_id: s_ded,
            worker_id: 10,
            worker_addr,
            epoch: PlacementEpoch(3),
            network_id: 700,
            region_id: 1,
        }),
    );
    dir.set_location(
        s_egr,
        LookupResult::Found(SandboxLocation {
            job_id: s_egr,
            worker_id: 10,
            worker_addr,
            epoch: PlacementEpoch(4),
            network_id: 800,
            region_id: 1,
        }),
    );

    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_egress_ip);
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            shared_egress_ips: shared_ips,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        Arc::new(AllocatorPortBlockLookup(Arc::clone(&allocator))),
        dir,
    );

    let edge = EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .unwrap();

    // A) Dedicated IPv4 ingress packet
    let ded_pkt = build_ipv4_tcp_packet(remote_ip, dedicated_v4, 55555, 443, 1, 0, 0x02, b"SYN");
    internet_sender
        .send_to(&ded_pkt, edge.internet_addr())
        .unwrap();
    let frame = recv_udp(&worker_sock);
    let hdr = TunnelHeader::decode(&frame).unwrap();
    assert_eq!(hdr.msg_type, TunnelMessageType::Data);
    assert_eq!(hdr.job_id, s_ded);
    assert_eq!(hdr.network_id, 700);
    assert_eq!(hdr.epoch, PlacementEpoch(3));
    assert!(hdr.flags.contains(TunnelFlags::DEDICATED_INGRESS));
    assert_eq!(&frame[TunnelHeader::WIRE_LEN..], ded_pkt.as_slice());

    // B) Dedicated IPv6 ingress packet
    let ded_v6_pkt = build_ipv6_packet("2001:db8::9".parse().unwrap(), dedicated_v6, 6, b"v6-syn");
    internet_sender
        .send_to(&ded_v6_pkt, edge.internet_addr())
        .unwrap();
    let frame_v6 = recv_udp(&worker_sock);
    let hdr_v6 = TunnelHeader::decode(&frame_v6).unwrap();
    assert_eq!(hdr_v6.job_id, s_ded);
    assert_eq!(&frame_v6[TunnelHeader::WIRE_LEN..], ded_v6_pkt.as_slice());

    // C) Shared-IPv4 TCP egress return packet -> mapped via port block -> s_egr
    let tcp_ret = build_ipv4_tcp_packet(
        remote_ip,
        shared_egress_ip,
        443,
        grant.first_port() + 17,
        10,
        20,
        0x12,
        b"SYNACK",
    );
    internet_sender
        .send_to(&tcp_ret, edge.internet_addr())
        .unwrap();
    let frame_egr = recv_udp(&worker_sock);
    let hdr_egr = TunnelHeader::decode(&frame_egr).unwrap();
    assert_eq!(hdr_egr.job_id, s_egr);
    assert_eq!(hdr_egr.network_id, 800);
    assert!(hdr_egr.flags.contains(TunnelFlags::EGRESS_RETURN));
    assert_eq!(&frame_egr[TunnelHeader::WIRE_LEN..], tcp_ret.as_slice());

    // D) Shared-IPv4 ICMP Echo Reply -> mapped via icmp_echo_id -> s_egr
    let icmp_ret = build_ipv4_icmp_echo(
        remote_ip,
        shared_egress_ip,
        ICMP_ECHO_REPLY,
        grant.last_port(),
        7,
        b"pong",
    );
    internet_sender
        .send_to(&icmp_ret, edge.internet_addr())
        .unwrap();
    let frame_icmp = recv_udp(&worker_sock);
    let hdr_icmp = TunnelHeader::decode(&frame_icmp).unwrap();
    assert_eq!(hdr_icmp.job_id, s_egr);
    assert_eq!(&frame_icmp[TunnelHeader::WIRE_LEN..], icmp_ret.as_slice());

    let metrics = edge.metrics();
    assert_eq!(metrics.dedicated_ingress_routed, 2);
    assert_eq!(metrics.egress_returns_routed, 2);
}

// ---------------------------------------------------------------------------
// 2. ICMP error quoted-header parsing & routing (Dest Unreachable/PMTUD, Time Exceeded, Param Problem)
// ---------------------------------------------------------------------------

#[test]
fn t7a_icmp_error_quoted_header_routes_to_exact_sandbox() {
    let worker_sock = bind_udp_loopback();
    let worker_addr = worker_sock.local_addr().unwrap();
    let sender = bind_udp_loopback();

    let shared_ip = Ipv4Addr::new(198, 51, 100, 1);
    let router_ip = Ipv4Addr::new(203, 0, 113, 1);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 88);

    let s1 = JobId::new(1, 1);
    let s2 = JobId::new(1, 2);

    let allocator = Arc::new(RwLock::new(
        PortBlockAllocator::new(PoolConfig::default()).unwrap(),
    ));
    let (b1, b2) = {
        let mut a = allocator.write().unwrap();
        a.register_address(PoolId::Shared, shared_ip, 1).unwrap();
        (
            a.allocate_block(PoolId::Shared, s1, 1_000).unwrap(),
            a.allocate_block(PoolId::Shared, s2, 1_000).unwrap(),
        )
    };

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    for (sid, net) in [(s1, 11), (s2, 22)] {
        dir.set_location(
            sid,
            LookupResult::Found(SandboxLocation {
                job_id: sid,
                worker_id: 1,
                worker_addr,
                epoch: PlacementEpoch(1),
                network_id: net,
                region_id: 1,
            }),
        );
    }

    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            shared_egress_ips: shared_ips,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        Arc::new(AllocatorPortBlockLookup(allocator)),
        dir,
    );

    let edge = EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .unwrap();

    // 1. ICMP Dest Unreachable / Fragmentation Needed (type 3, code 4, PMTUD) quoting s1's outbound TCP
    let s1_outbound_tcp = build_ipv4_tcp_packet(
        shared_ip,
        remote_ip,
        b1.first_port() + 9,
        443,
        1000,
        0,
        0x18,
        b"big-payload",
    );
    let pmtud = build_ipv4_icmp_error(
        router_ip,
        shared_ip,
        ICMP_DEST_UNREACHABLE,
        ICMP_CODE_FRAG_NEEDED,
        1380,
        &s1_outbound_tcp,
    );
    sender.send_to(&pmtud, edge.internet_addr()).unwrap();
    let f1 = recv_udp(&worker_sock);
    assert_eq!(TunnelHeader::decode(&f1).unwrap().job_id, s1);
    assert_eq!(&f1[TunnelHeader::WIRE_LEN..], pmtud.as_slice());

    // 2. ICMP Time Exceeded (type 11) quoting s2's outbound UDP traceroute probe
    let s2_outbound_udp =
        build_ipv4_udp_packet(shared_ip, remote_ip, b2.first_port() + 3, 33434, b"trace");
    let ttl_exp = build_ipv4_icmp_error(
        router_ip,
        shared_ip,
        ICMP_TIME_EXCEEDED,
        0,
        0,
        &s2_outbound_udp,
    );
    sender.send_to(&ttl_exp, edge.internet_addr()).unwrap();
    let f2 = recv_udp(&worker_sock);
    assert_eq!(TunnelHeader::decode(&f2).unwrap().job_id, s2);

    // 3. ICMP Parameter Problem (type 12) quoting s1's outbound ICMP Echo Request
    let s1_outbound_ping =
        build_ipv4_icmp_echo(shared_ip, remote_ip, 8, b1.last_port(), 1, b"ping-body");
    let param_prob = build_ipv4_icmp_error(
        router_ip,
        shared_ip,
        ICMP_PARAM_PROBLEM,
        0,
        0,
        &s1_outbound_ping,
    );
    sender.send_to(&param_prob, edge.internet_addr()).unwrap();
    let f3 = recv_udp(&worker_sock);
    assert_eq!(TunnelHeader::decode(&f3).unwrap().job_id, s1);

    assert_eq!(edge.metrics().icmp_errors_routed, 3);
}

// ---------------------------------------------------------------------------
// 3. Non-first IPv4 fragment drop on shared egress IP vs full fragment pass on dedicated IP
// ---------------------------------------------------------------------------

#[test]
fn t7a_fragment_policy_drops_non_first_on_shared_ip_and_forwards_all_on_dedicated_ip() {
    let worker_sock = bind_udp_loopback();
    let worker_addr = worker_sock.local_addr().unwrap();
    let sender = bind_udp_loopback();

    let shared_ip = Ipv4Addr::new(198, 51, 100, 1);
    let dedicated_ip = Ipv4Addr::new(198, 51, 100, 50);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 9);

    let s_egr = JobId::new(1, 10);
    let s_ded = JobId::new(1, 20);

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_port_block(shared_ip, 0, LookupResult::Found(s_egr));
    dir.set_dedicated_ip(IpAddr::V4(dedicated_ip), LookupResult::Found(s_ded));
    for sid in [s_egr, s_ded] {
        dir.set_location(
            sid,
            LookupResult::Found(SandboxLocation {
                job_id: sid,
                worker_id: 1,
                worker_addr,
                epoch: PlacementEpoch(1),
                network_id: 1,
                region_id: 1,
            }),
        );
    }

    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            shared_egress_ips: shared_ips,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir,
    );
    let edge = EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .unwrap();

    // Shared egress IP: non-first fragment (offset = 185 > 0) MUST be dropped deterministically!
    let shared_non_first = build_ipv4_packet(
        remote_ip,
        shared_ip,
        IPPROTO_UDP,
        0x1111,
        false,
        185,
        &[0xaa; 64],
    );
    sender
        .send_to(&shared_non_first, edge.internet_addr())
        .unwrap();
    expect_no_udp(&worker_sock, Duration::from_millis(60));
    assert_eq!(edge.metrics().non_first_fragments_dropped, 1);

    // Dedicated public IP: BOTH first fragment (MF=1, offset=0) AND non-first fragment (offset=185) pass cleanly!
    let ded_frag0 = build_ipv4_packet(
        remote_ip,
        dedicated_ip,
        IPPROTO_UDP,
        0x2222,
        true,
        0,
        &[0x01, 0xbb, 0x01, 0xbb, 0x00, 0x40, 0x00, 0x00, 0xde, 0xad],
    );
    let ded_frag1 = build_ipv4_packet(
        remote_ip,
        dedicated_ip,
        IPPROTO_UDP,
        0x2222,
        false,
        185,
        &[0xbe, 0xef, 0xca, 0xfe],
    );
    sender.send_to(&ded_frag0, edge.internet_addr()).unwrap();
    sender.send_to(&ded_frag1, edge.internet_addr()).unwrap();

    let r0 = recv_udp(&worker_sock);
    let r1 = recv_udp(&worker_sock);
    assert_eq!(TunnelHeader::decode(&r0).unwrap().job_id, s_ded);
    assert_eq!(TunnelHeader::decode(&r1).unwrap().job_id, s_ded);
    assert_eq!(&r0[TunnelHeader::WIRE_LEN..], ded_frag0.as_slice());
    assert_eq!(&r1[TunnelHeader::WIRE_LEN..], ded_frag1.as_slice());

    let metrics = edge.metrics();
    assert_eq!(metrics.non_first_fragments_dropped, 1);
    assert_eq!(metrics.dedicated_fragments_forwarded, 2);
}

// ---------------------------------------------------------------------------
// 4. Cold-lookup brief packet hold delivers the first reply without dropping
// ---------------------------------------------------------------------------

struct DelayedLocationLookup {
    calls: AtomicUsize,
    ready_after_calls: usize,
    location: SandboxLocation,
}

impl LocationLookup for DelayedLocationLookup {
    fn lookup_location(&self, job_id: JobId) -> LookupResult<SandboxLocation> {
        if job_id != self.location.job_id {
            return LookupResult::NotFound;
        }
        let prev = self.calls.fetch_add(1, Ordering::SeqCst);
        if prev + 1 < self.ready_after_calls {
            LookupResult::Pending
        } else {
            LookupResult::Found(self.location.clone())
        }
    }
}

#[test]
fn t7a_cold_lookup_packet_hold_delivers_first_reply_without_dropping() {
    let worker_sock = bind_udp_loopback();
    let worker_addr = worker_sock.local_addr().unwrap();
    let sender = bind_udp_loopback();

    let shared_ip = Ipv4Addr::new(198, 51, 100, 1);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 7);
    let sid = JobId::new(3, 303);

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_port_block(shared_ip, 0, LookupResult::Found(sid));

    // Simulate a cold location lookup that returns Pending for the first 4 polls (~4-8 ms), then resolves!
    let delayed_loc = Arc::new(DelayedLocationLookup {
        calls: AtomicUsize::new(0),
        ready_after_calls: 5,
        location: SandboxLocation {
            job_id: sid,
            worker_id: 9,
            worker_addr,
            epoch: PlacementEpoch(2),
            network_id: 99,
            region_id: 1,
        },
    });

    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            shared_egress_ips: shared_ips,
            hold_ttl: Duration::from_millis(200),
            max_held_per_key: 16,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir,
        delayed_loc,
    );

    let edge = EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .unwrap();

    // Send the very first SYN-ACK reply while lookup is cold.
    let first_reply = build_ipv4_tcp_packet(
        remote_ip,
        shared_ip,
        443,
        1024 + 2,
        1,
        2,
        0x12,
        b"FIRST-REPLY",
    );
    sender.send_to(&first_reply, edge.internet_addr()).unwrap();

    // The packet MUST be held briefly and delivered cleanly once lookup resolves!
    let delivered = recv_udp(&worker_sock);
    assert_eq!(TunnelHeader::decode(&delivered).unwrap().job_id, sid);
    assert_eq!(&delivered[TunnelHeader::WIRE_LEN..], first_reply.as_slice());

    let metrics = edge.metrics();
    assert_eq!(metrics.packets_held, 1);
    assert_eq!(metrics.held_packets_delivered, 1);
    assert_eq!(metrics.hold_timeout_drops, 0);
}

// ---------------------------------------------------------------------------
// 5. Moved reply, UnknownSandbox, & on_worker_departed with monotonic epoch enforcement
// ---------------------------------------------------------------------------

#[test]
fn t7a_moved_reply_and_worker_departure_eviction_enforce_monotonic_epochs() {
    let w1_sock = bind_udp_loopback();
    let w2_sock = bind_udp_loopback();
    let w3_sock = bind_udp_loopback();
    let sender = bind_udp_loopback();

    let dedicated_ip = Ipv4Addr::new(198, 51, 100, 77);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 33);
    let sid = JobId::new(4, 404);

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_dedicated_ip(IpAddr::V4(dedicated_ip), LookupResult::Found(sid));
    dir.set_location(
        sid,
        LookupResult::Found(SandboxLocation {
            job_id: sid,
            worker_id: 1,
            worker_addr: w1_sock.local_addr().unwrap(),
            epoch: PlacementEpoch(5),
            network_id: 50,
            region_id: 1,
        }),
    );

    let router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir.clone(),
    );
    let edge = EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .unwrap();

    // 1. Initial packet routes to Worker 1 at epoch 5.
    let p1 = build_ipv4_tcp_packet(remote_ip, dedicated_ip, 50000, 80, 1, 0, 0x10, b"pkt1");
    sender.send_to(&p1, edge.internet_addr()).unwrap();
    let f1 = recv_udp(&w1_sock);
    assert_eq!(TunnelHeader::decode(&f1).unwrap().epoch, PlacementEpoch(5));

    // 2. Worker 1 replies `Moved` -> Worker 2 at epoch 6.
    let moved_w2 = encode_moved_frame(
        sid,
        50,
        1,
        1,
        &MovedPayload {
            new_worker_id: 2,
            new_epoch: PlacementEpoch(6),
            new_region_id: 1,
            new_worker_addr: w2_sock.local_addr().unwrap(),
        },
    )
    .unwrap();
    w1_sock.send_to(&moved_w2, edge.tunnel_addr()).unwrap();
    // Wait briefly for edge to process Moved control frame.
    let wait_deadline = Instant::now() + Duration::from_secs(1);
    while edge.metrics().moved_updates_applied < 1 && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(edge.metrics().moved_updates_applied, 1);

    // 3. A stale `Moved` pointing back to Worker 1 at epoch 5 MUST be rejected (no routing loop!).
    let stale_moved = encode_moved_frame(
        sid,
        50,
        1,
        1,
        &MovedPayload {
            new_worker_id: 1,
            new_epoch: PlacementEpoch(5),
            new_region_id: 1,
            new_worker_addr: w1_sock.local_addr().unwrap(),
        },
    )
    .unwrap();
    w2_sock.send_to(&stale_moved, edge.tunnel_addr()).unwrap();
    let wait_stale = Instant::now() + Duration::from_secs(1);
    while edge.metrics().stale_epochs_rejected < 1 && Instant::now() < wait_stale {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(edge.metrics().stale_epochs_rejected, 1);

    // Next packet goes straight to Worker 2 at epoch 6!
    let p2 = build_ipv4_tcp_packet(remote_ip, dedicated_ip, 50000, 80, 2, 0, 0x10, b"pkt2");
    sender.send_to(&p2, edge.internet_addr()).unwrap();
    let f2 = recv_udp(&w2_sock);
    assert_eq!(TunnelHeader::decode(&f2).unwrap().epoch, PlacementEpoch(6));

    // 4. Membership event `on_worker_departed(2)` evicts Worker 2 immediately;
    //    directory now has Worker 3 at epoch 7 -> next packet immediately routes to Worker 3!
    dir.set_location(
        sid,
        LookupResult::Found(SandboxLocation {
            job_id: sid,
            worker_id: 3,
            worker_addr: w3_sock.local_addr().unwrap(),
            epoch: PlacementEpoch(7),
            network_id: 50,
            region_id: 1,
        }),
    );
    assert_eq!(edge.on_worker_departed(2), 1);

    let p3 = build_ipv4_tcp_packet(remote_ip, dedicated_ip, 50000, 80, 3, 0, 0x10, b"pkt3");
    sender.send_to(&p3, edge.internet_addr()).unwrap();
    let f3 = recv_udp(&w3_sock);
    assert_eq!(TunnelHeader::decode(&f3).unwrap().epoch, PlacementEpoch(7));

    // 5. UnknownSandbox from Worker 3 at epoch 7 evicts cache entry cleanly.
    let unk = encode_unknown_sandbox_frame(sid, 50, PlacementEpoch(7), 1, 1).unwrap();
    w3_sock.send_to(&unk, edge.tunnel_addr()).unwrap();
    let wait_unk = Instant::now() + Duration::from_secs(1);
    while edge.metrics().unknown_sandbox_evictions < 1 && Instant::now() < wait_unk {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(edge.metrics().unknown_sandbox_evictions, 1);
}

// ---------------------------------------------------------------------------
// 6. L10 Cross-region hairpin relay with AEAD encryption + tamper & replay rejection
// ---------------------------------------------------------------------------

#[test]
fn l10_cross_region_hairpin_relay_encrypts_both_directions_and_rejects_tamper() {
    let worker_b_sock = bind_udp_loopback();
    let worker_b_addr = worker_b_sock.local_addr().unwrap();
    let internet_client_sock = bind_udp_loopback();
    let internet_client_addr = internet_client_sock.local_addr().unwrap();

    let region_a_id = 1u16;
    let region_b_id = 2u16;
    let pub_ip_region_a = Ipv4Addr::new(198, 51, 100, 90);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 200);
    let sid = JobId::new(7, 707);

    // Sandbox owns public IP in Region A, but has moved to Worker B in Region B!
    let shared_dir = Arc::new(InMemoryDirectory::new(1024, 64));
    shared_dir.set_dedicated_ip(IpAddr::V4(pub_ip_region_a), LookupResult::Found(sid));
    shared_dir.set_location(
        sid,
        LookupResult::Found(SandboxLocation {
            job_id: sid,
            worker_id: 200,
            worker_addr: worker_b_addr,
            epoch: PlacementEpoch(11),
            network_id: 555,
            region_id: region_b_id,
        }),
    );

    let mut local_ded_a = HashSet::new();
    local_ded_a.insert(IpAddr::V4(pub_ip_region_a));
    let router_a = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_a_id,
            local_dedicated_ips: local_ded_a,
            ..EdgeRouterConfig::default()
        },
        shared_dir.clone(),
        shared_dir.clone(),
        shared_dir.clone(),
    );

    let router_b = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_b_id,
            ..EdgeRouterConfig::default()
        },
        shared_dir.clone(),
        shared_dir.clone(),
        shared_dir.clone(),
    );

    let edge_a = EdgeUdpNode::spawn(
        router_a,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        Some(internet_client_addr),
    )
    .unwrap();

    let edge_b = EdgeUdpNode::spawn(
        router_b,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .unwrap();

    // Configure directional ChaCha20-Poly1305 keys between Region A and Region B.
    let key_a_to_b = [0x11u8; 32];
    let key_b_to_a = [0x22u8; 32];
    edge_a.add_remote_region_peer(RemoteRegionPeer {
        region_id: region_b_id,
        peer_edge_addr: edge_b.inter_region_addr(),
        key_id: 1,
        tx_key: key_a_to_b,
        rx_key: key_b_to_a,
    });
    edge_b.add_remote_region_peer(RemoteRegionPeer {
        region_id: region_a_id,
        peer_edge_addr: edge_a.inter_region_addr(),
        key_id: 1,
        tx_key: key_b_to_a,
        rx_key: key_a_to_b,
    });
    edge_b.register_remote_public_ip(IpAddr::V4(pub_ip_region_a), region_a_id);

    // 1. Return direction: Internet -> Edge A -> (encrypted AEAD) -> Edge B -> Worker B!
    let inbound_pkt = build_ipv4_tcp_packet(
        remote_ip,
        pub_ip_region_a,
        443,
        40001,
        10,
        20,
        0x18,
        b"hairpin-return-secret",
    );
    internet_client_sock
        .send_to(&inbound_pkt, edge_a.internet_addr())
        .unwrap();

    let arrived_at_worker_b = recv_udp(&worker_b_sock);
    let hdr = TunnelHeader::decode(&arrived_at_worker_b).unwrap();
    assert_eq!(hdr.job_id, sid);
    assert_eq!(hdr.src_region_id, region_b_id);
    assert_eq!(hdr.dst_region_id, region_b_id);
    assert!(hdr.flags.contains(TunnelFlags::HAIRPIN_RETURN));
    assert!(!hdr.flags.contains(TunnelFlags::ENCRYPTED));
    assert_eq!(
        &arrived_at_worker_b[TunnelHeader::WIRE_LEN..],
        inbound_pkt.as_slice()
    );

    // 2. Outbound reply direction: Worker B (stamped with Region A's public IP) -> Edge B -> (encrypted AEAD) -> Edge A -> Internet!
    let outbound_reply = build_ipv4_tcp_packet(
        pub_ip_region_a,
        remote_ip,
        40001,
        443,
        20,
        35,
        0x18,
        b"hairpin-outbound-reply",
    );
    let mut worker_out_frame = Vec::new();
    let out_hdr = TunnelHeader::data(
        sid,
        555,
        PlacementEpoch(11),
        region_b_id,
        region_a_id,
        TunnelFlags::HAIRPIN_OUTBOUND,
        outbound_reply.len() as u32,
    );
    encode_data_frame_into(&out_hdr, &outbound_reply, &mut worker_out_frame).unwrap();
    worker_b_sock
        .send_to(&worker_out_frame, edge_b.tunnel_addr())
        .unwrap();

    let arrived_at_internet = recv_udp(&internet_client_sock);
    assert_eq!(arrived_at_internet, outbound_reply);

    assert_eq!(edge_a.metrics().hairpin_return_sent, 1);
    assert_eq!(edge_b.metrics().hairpin_return_received, 1);
    assert_eq!(edge_b.metrics().hairpin_outbound_sent, 1);
    assert_eq!(edge_a.metrics().hairpin_outbound_emitted, 1);

    // 3. Tamper rejection & replay rejection verified directly on EdgeRouter.
    let mut unit_a = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_a_id,
            ..EdgeRouterConfig::default()
        },
        shared_dir.clone(),
        shared_dir.clone(),
        shared_dir.clone(),
    );
    unit_a.add_remote_region_peer(RemoteRegionPeer {
        region_id: region_b_id,
        peer_edge_addr: "127.0.0.1:9".parse().unwrap(),
        key_id: 1,
        tx_key: key_a_to_b,
        rx_key: key_b_to_a,
    });
    let mut unit_b = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_b_id,
            ..EdgeRouterConfig::default()
        },
        shared_dir.clone(),
        shared_dir.clone(),
        shared_dir,
    );
    unit_b.add_remote_region_peer(RemoteRegionPeer {
        region_id: region_a_id,
        peer_edge_addr: "127.0.0.1:9".parse().unwrap(),
        key_id: 1,
        tx_key: key_b_to_a,
        rx_key: key_a_to_b,
    });

    let now = Instant::now();
    let RouteAction::HairpinToRegion { frame: sealed, .. } =
        unit_a.route_internet_packet(&inbound_pkt, now)
    else {
        panic!("expected HairpinToRegion");
    };

    // Flip 1 bit in ciphertext -> rejected as HairpinAuthFailed!
    let mut tampered = sealed.clone();
    let mid = tampered.len() - 20;
    tampered[mid] ^= 0x01;
    assert_eq!(
        unit_b.handle_inter_region_frame(&tampered, now),
        rvisor_infra_edge::router::InterRegionAction::Dropped(DropReason::HairpinAuthFailed)
    );
    assert_eq!(unit_b.metrics().hairpin_auth_failures, 1);

    // Authentic frame succeeds once, then exact replay is rejected!
    assert!(matches!(
        unit_b.handle_inter_region_frame(&sealed, now),
        rvisor_infra_edge::router::InterRegionAction::ForwardToWorker { .. }
    ));
    assert_eq!(
        unit_b.handle_inter_region_frame(&sealed, now),
        rvisor_infra_edge::router::InterRegionAction::Dropped(DropReason::HairpinReplayRejected)
    );
    assert_eq!(unit_b.metrics().hairpin_replay_rejects, 1);
}

// ---------------------------------------------------------------------------
// 7. T10 Port-block allocator: unused reuse, 60s quarantine, growth, tenant pool, worker-loss survival
// ---------------------------------------------------------------------------

#[test]
fn t10_port_block_allocator_quarantine_growth_tenant_pool_and_worker_loss_survival() {
    // Use 4 blocks per IP (256 ports: 1024..1280) to exercise exhaustion and exact reuse cleanly.
    let cfg = PoolConfig {
        port_start: 1024,
        port_end: 1280,
        block_size: 64,
        quarantine_ms: 60_000,
    };
    let mut alloc = PortBlockAllocator::new(cfg).unwrap();
    let shared_ip = Ipv4Addr::new(198, 51, 100, 10);
    let tenant_ip = Ipv4Addr::new(198, 51, 100, 200);
    assert_eq!(
        alloc
            .register_address(PoolId::Shared, shared_ip, 1)
            .unwrap(),
        4
    );
    assert_eq!(
        alloc
            .register_address(PoolId::Tenant(42), tenant_ip, 1)
            .unwrap(),
        4
    );

    // 1. Unused instant reuse: allocate all 4 shared blocks, release 1 unused -> reusable at same ms!
    let s1 = JobId::new(1, 1);
    let s2 = JobId::new(1, 2);
    let s3 = JobId::new(1, 3);
    let s4 = JobId::new(1, 4);
    let b1 = alloc.allocate_block(PoolId::Shared, s1, 1_000).unwrap();
    let _b2 = alloc.allocate_block(PoolId::Shared, s2, 1_000).unwrap();
    let _b3 = alloc.allocate_block(PoolId::Shared, s3, 1_000).unwrap();
    let _b4 = alloc.allocate_block(PoolId::Shared, s4, 1_000).unwrap();
    assert_eq!(
        alloc.allocate_block(PoolId::Shared, JobId::new(1, 5), 1_000),
        Err(AllocatorError::PoolExhausted(PoolId::Shared))
    );

    alloc.release_sandbox_blocks(s1, false, 1_000);
    let s5 = JobId::new(1, 5);
    let b5 = alloc.allocate_block(PoolId::Shared, s5, 1_000).unwrap();
    assert_eq!(b5.block_index, b1.block_index); // instantly reused!

    // 2. Used 60s quarantine: release s5 with was_used = true -> CANNOT be double-lent for 60s!
    alloc.release_sandbox_blocks(s5, true, 5_000);
    assert_eq!(alloc.lookup_owner(shared_ip, b5.first_port()), None);
    assert_eq!(
        alloc.allocate_block(PoolId::Shared, JobId::new(1, 6), 64_999),
        Err(AllocatorError::PoolExhausted(PoolId::Shared))
    );
    // At 65_000 ms (exactly 60s later), block leaves quarantine and is assignable.
    let s6 = JobId::new(1, 6);
    let b6 = alloc.allocate_block(PoolId::Shared, s6, 65_000).unwrap();
    assert_eq!(b6.block_index, b5.block_index);

    // 3. Multi-block growth & Tenant-reserved pool isolation!
    let t_sandbox = JobId::new(9, 900);
    let tb1 = alloc
        .allocate_block(PoolId::Tenant(42), t_sandbox, 70_000)
        .unwrap();
    let tb2 = alloc
        .allocate_additional_block(PoolId::Tenant(42), t_sandbox, 70_001)
        .unwrap();
    let tb3 = alloc
        .allocate_additional_block(PoolId::Tenant(42), t_sandbox, 70_002)
        .unwrap();
    assert_eq!(tb1.public_ip, tenant_ip);
    assert_eq!(tb2.public_ip, tenant_ip);
    assert_eq!(tb3.public_ip, tenant_ip);
    assert_ne!(tb1.block_index, tb2.block_index);
    assert_ne!(tb2.block_index, tb3.block_index);
    assert_eq!(alloc.blocks_for_sandbox(t_sandbox).len(), 3);
    assert_eq!(
        alloc.lookup_owner(tenant_ip, tb1.first_port()),
        Some(t_sandbox)
    );
    assert_eq!(
        alloc.lookup_owner(tenant_ip, tb2.last_port()),
        Some(t_sandbox)
    );
    assert_eq!(
        alloc.lookup_owner(tenant_ip, tb3.first_port() + 10),
        Some(t_sandbox)
    );

    // 4. Worker-loss survival (Hazard B:F1.1 / D1):
    //    Suppose s2 started on Worker W1, moved to W2, while s3 & s4 stayed on W1.
    //    Now W1 is drained and terminated (so s3 & s4 exit and release their blocks).
    //    s2's block MUST remain intact and owned by s2, never stranded or re-lent!
    let s2_block = alloc.blocks_for_sandbox(s2)[0];
    alloc.release_sandbox_blocks(s3, true, 80_000);
    alloc.release_sandbox_blocks(s4, true, 80_000);

    // Even after W1's sandboxes' quarantine expires, s2 still owns its block!
    assert_eq!(alloc.reap_pool_expired(PoolId::Shared, 200_000), 2);
    assert_eq!(
        alloc.lookup_owner(shared_ip, s2_block.first_port()),
        Some(s2)
    );
    // Re-allocating the 2 freed slots from W1 never collides with s2's block!
    let new_a = alloc
        .allocate_block(PoolId::Shared, JobId::new(1, 50), 200_000)
        .unwrap();
    let new_b = alloc
        .allocate_block(PoolId::Shared, JobId::new(1, 51), 200_000)
        .unwrap();
    assert_ne!(new_a.block_index, s2_block.block_index);
    assert_ne!(new_b.block_index, s2_block.block_index);
    assert_eq!(
        alloc.lookup_owner(shared_ip, s2_block.first_port()),
        Some(s2)
    );
}

// ---------------------------------------------------------------------------
// 8. T7b Shared-IPv4 SNI TCP Proxy: 1-byte split >2KiB PQ ClientHello, PROXY v2, splice, GLB, bounded drain
// ---------------------------------------------------------------------------

#[test]
fn t7b_sni_proxy_split_pq_hello_proxy_v2_splice_and_bounded_drain() {
    // Spawn mock warden ingress listener that verifies PROXY v2 header + exact raw PQ ClientHello + bidirectional splice!
    let backend_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();

    // Build a > 2 KiB post-quantum ClientHello split across 3 TLS records!
    let pq_hello = build_tls_client_hello("pq-app.tenant1.rvisor.dev", 1900, 800);
    assert!(pq_hello.len() > 2_000);
    let expected_hello = pq_hello.clone();

    let (client_addr_tx, client_addr_rx) = std::sync::mpsc::channel::<SocketAddr>();
    let backend_thread = thread::spawn(move || {
        // Connection 1: PQ 1-byte-at-a-time test + bidirectional encrypted byte splice
        {
            let (mut s1, _) = backend_listener.accept().unwrap();
            let mut pv2_buf = [0u8; 28];
            s1.read_exact(&mut pv2_buf).unwrap();
            assert_eq!(&pv2_buf[..12], &PROXY_V2_SIGNATURE);
            let (pv2, len) = ProxyV2Header::decode(&pv2_buf).unwrap();
            assert_eq!(len, 28);
            assert_eq!(pv2.command, ProxyV2Command::Proxy);
            let reported_client = pv2.src_addr.expect("PROXY v2 must carry real client addr");
            client_addr_tx.send(reported_client).unwrap();

            // Exact raw ClientHello bytes arrived untouched (edge NEVER terminated TLS!)
            let mut got_hello = vec![0u8; expected_hello.len()];
            s1.read_exact(&mut got_hello).unwrap();
            assert_eq!(got_hello, expected_hello);

            // Bidirectional raw encrypted payload splice
            let mut c2b = [0u8; 32];
            s1.read_exact(&mut c2b).unwrap();
            assert_eq!(&c2b, b"ENCRYPTED-TLS13-APP-DATA-0123456");
            s1.write_all(b"ENCRYPTED-SERVER-REPLY-987654321").unwrap();
        } // s1 closes cleanly here!

        // Connection 2: short-lived connection that finishes naturally DURING drain!
        // Connection 3: long-lived connection held open past drain timeout to verify forced reset!
        let mut handles = Vec::new();
        for idx in 0..2 {
            if let Ok((mut s, _)) = backend_listener.accept() {
                handles.push(thread::spawn(move || {
                    let mut drain_buf = [0u8; 4096];
                    if idx == 0 {
                        // Graceful conn: wait briefly then read until client closes.
                        while let Ok(n) = s.read(&mut drain_buf) {
                            if n == 0 {
                                break;
                            }
                        }
                    } else {
                        // Stuck conn: read until proxy forcibly resets us at drain timeout.
                        while let Ok(n) = s.read(&mut drain_buf) {
                            if n == 0 {
                                break;
                            }
                        }
                    }
                }));
            }
        }
        for h in handles {
            let _ = h.join();
        }
    });

    let sni_dir = Arc::new(InMemorySniDirectory::default());
    sni_dir.insert(
        "pq-app.tenant1.rvisor.dev",
        SniTarget {
            job_id: JobId::new(1, 443),
            backend_addr,
            network_id: 1,
        },
    );

    let mut proxy = SniProxyServer::start(SniProxyConfig::default(), sni_dir).unwrap();
    let proxy_addr = proxy.local_addr();

    // --- Connection 1: drip-feed PQ ClientHello 1 byte at a time! ---
    let mut client1 = TcpStream::connect(proxy_addr).unwrap();
    client1.set_nodelay(true).unwrap();
    let real_client1_addr = client1.local_addr().unwrap();

    for byte in &pq_hello {
        client1.write_all(&[*byte]).unwrap();
    }
    client1
        .write_all(b"ENCRYPTED-TLS13-APP-DATA-0123456")
        .unwrap();

    let mut reply1 = [0u8; 32];
    client1.read_exact(&mut reply1).unwrap();
    assert_eq!(&reply1, b"ENCRYPTED-SERVER-REPLY-987654321");

    // Verify backend saw our EXACT real client IP:port in the PROXY protocol v2 binary preamble!
    let seen_by_warden = client_addr_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(seen_by_warden, real_client1_addr);
    drop(client1);

    // Wait briefly for conn 1 to unregister cleanly.
    let wait_c1 = Instant::now() + Duration::from_secs(1);
    while proxy.active_connections() > 0 && Instant::now() < wait_c1 {
        thread::sleep(Duration::from_millis(2));
    }

    // --- Connections 2 & 3: one finishes naturally during drain, one stays open past timeout! ---
    let mut client_graceful = TcpStream::connect(proxy_addr).unwrap();
    client_graceful.write_all(&pq_hello).unwrap();
    let mut client_stuck = TcpStream::connect(proxy_addr).unwrap();
    client_stuck.write_all(&pq_hello).unwrap();
    let wait_c2 = Instant::now() + Duration::from_secs(2);
    while proxy.metrics().connections_routed < 3 && Instant::now() < wait_c2 {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(proxy.metrics().connections_routed, 3);
    assert_eq!(proxy.active_connections(), 2);

    // Close `client_graceful` 30ms into the 150ms drain window; keep `client_stuck` open!
    let closer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        let _ = client_graceful.shutdown(Shutdown::Both);
        drop(client_graceful);
    });

    let report = proxy.begin_drain(Duration::from_millis(150));
    closer.join().unwrap();
    assert_eq!(report.drained_gracefully, 1);
    assert_eq!(report.forcibly_reset, 1);
    assert!(report.elapsed >= Duration::from_millis(130));
    assert!(report.elapsed < Duration::from_secs(2));

    // New connections MUST be refused after drain begins.
    assert!(TcpStream::connect(proxy_addr).is_err());

    // Stuck client should observe EOF/reset cleanly now.
    let mut eof_buf = [0u8; 16];
    client_stuck
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    assert!(matches!(client_stuck.read(&mut eof_buf), Ok(0) | Err(_)));
    let _ = client_stuck.shutdown(Shutdown::Both);
    backend_thread.join().unwrap();

    // Verify GLB consistent-hash primary/secondary fallback helper.
    let mut ring = ConsistentHashRing::new(
        vec![
            ProxyNode {
                node_id: "n1".into(),
                addr: "127.0.0.1:4431".parse().unwrap(),
                draining: false,
            },
            ProxyNode {
                node_id: "n2".into(),
                addr: "127.0.0.1:4432".parse().unwrap(),
                draining: false,
            },
        ],
        64,
    );
    let (pri, sec) = ring.select_primary_secondary(b"client-flow-1").unwrap();
    let sec = sec.unwrap();
    ring.set_draining(&pri.node_id, true);
    assert_eq!(
        ring.glb_decide(b"client-flow-1", &pri.node_id, false),
        GlbDecision::ForwardToPeer(sec)
    );
}

// ---------------------------------------------------------------------------
// 9. T7c Resumable Exec & PTY Stream Router across sandbox move & edge restart
// ---------------------------------------------------------------------------

#[test]
fn t7c_resumable_exec_pty_stream_survives_sandbox_move_and_edge_restart() {
    let auth_key = b"rvisor-control-hmac-secret-key-32b".to_vec();
    let sid = JobId::new(5, 505);
    let session_id: u128 = 0xdead_beef_cafe_0001_0002_0003_0004_0005;

    // Verify separate /48 control-endpoint IPv6 derivation.
    let expected_ctrl_v6 = derive_control_ipv6(DEFAULT_CONTROL_PREFIX_48, sid);
    assert_eq!(
        extract_sandbox_from_control_ipv6(DEFAULT_CONTROL_PREFIX_48, expected_ctrl_v6),
        Some(sid)
    );

    // Start Warden 1 (Worker 1, epoch 1) and Warden 2 (Worker 2, epoch 2).
    let warden1 = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        PlacementEpoch(1),
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .unwrap();
    let warden2 = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        PlacementEpoch(2),
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .unwrap();

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_location(
        sid,
        LookupResult::Found(SandboxLocation {
            job_id: sid,
            worker_id: 1,
            worker_addr: warden1.local_addr(),
            epoch: PlacementEpoch(1),
            network_id: 10,
            region_id: 1,
        }),
    );

    // Start Edge Router #1.
    let mut edge1 = ControlStreamRouter::start(
        ControlRouterConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            control_prefix_48: DEFAULT_CONTROL_PREFIX_48,
            auth_key: auth_key.clone(),
            connect_timeout: Duration::from_secs(2),
        },
        dir.clone(),
    )
    .unwrap();

    let now_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    // 1. Forged token MUST be rejected by edge authentication!
    let mut bad_token = ControlAuthToken::sign(
        &auth_key,
        session_id,
        sid,
        99,
        now_unix_ms + 60_000,
        ControlStreamKind::Pty,
    );
    bad_token.mac[0] ^= 0xff;
    let mut bad_client = ResumableControlClient::new(bad_token, DEFAULT_MAX_REPLAY_BYTES);
    assert!(matches!(
        bad_client.connect(edge1.local_addr()),
        Err(ControlStreamError::RemoteError { code: 403, .. })
    ));
    assert_eq!(edge1.metrics().auth_failures, 1);

    // 2. Valid authenticated session connects to Worker 1 (epoch 1) via Edge #1.
    let token = ControlAuthToken::sign(
        &auth_key,
        session_id,
        sid,
        99,
        now_unix_ms + 60_000,
        ControlStreamKind::Pty,
    );
    let mut client = ResumableControlClient::new(token, DEFAULT_MAX_REPLAY_BYTES);
    let (ctrl_v6, epoch1) = client.connect(edge1.local_addr()).unwrap();
    assert_eq!(ctrl_v6, expected_ctrl_v6);
    assert_eq!(epoch1, PlacementEpoch(1));

    // Send first chunk and read echoed output.
    client.send_bytes(b"line-1:hello\n").unwrap();
    let out1 = client.recv_exact_output(b"line-1:hello\n".len()).unwrap();
    assert_eq!(out1, b"line-1:hello\n");
    assert_eq!(client.recv_offset(), 13);

    // 3. Disconnect client + simulate BOTH sandbox live move (Worker 1 -> Worker 2, epoch 2)
    //    AND edge restart (shutdown Edge #1, start fresh Edge #2)!
    client.disconnect();
    edge1.shutdown();

    // Migrate warden session state from Worker 1 -> Worker 2!
    let migrated_state = warden1
        .export_session(session_id)
        .expect("warden1 must hold session");
    warden2.import_session(migrated_state);
    // While client is disconnected during the move, guest produces PTY output on Worker 2!
    warden2
        .enqueue_server_output(session_id, b"while-moving-output\n")
        .unwrap();
    // And client also buffers stdin while disconnected!
    client.send_bytes(b"line-2:after-move\n").unwrap();

    // Update location directory to Worker 2 (epoch 2) and spin up brand-new Edge #2.
    dir.set_location(
        sid,
        LookupResult::Found(SandboxLocation {
            job_id: sid,
            worker_id: 2,
            worker_addr: warden2.local_addr(),
            epoch: PlacementEpoch(2),
            network_id: 10,
            region_id: 1,
        }),
    );
    let edge2 = ControlStreamRouter::start(
        ControlRouterConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            control_prefix_48: DEFAULT_CONTROL_PREFIX_48,
            auth_key,
            connect_timeout: Duration::from_secs(2),
        },
        dir,
    )
    .unwrap();

    // 4. Client reconnects through Edge #2 -> routed to Worker 2 (epoch 2),
    //    automatically receives exact replayed bytes emitted during move AND replays buffered stdin!
    let (ctrl_v6_2, epoch2) = client.connect(edge2.local_addr()).unwrap();
    assert_eq!(ctrl_v6_2, expected_ctrl_v6);
    assert_eq!(epoch2, PlacementEpoch(2));

    let expected_resumed = b"while-moving-output\nline-2:after-move\n";
    let out2 = client.recv_exact_output(expected_resumed.len()).unwrap();
    assert_eq!(out2, expected_resumed);

    // Send a third chunk after resumption and confirm exact total byte stream with ZERO loss or duplication!
    client.send_bytes(b"line-3:done\n").unwrap();
    let out3 = client.recv_exact_output(b"line-3:done\n".len()).unwrap();
    assert_eq!(out3, b"line-3:done\n");

    let full_output: Vec<u8> = [out1, out2, out3].concat();
    assert_eq!(
        full_output,
        b"line-1:hello\nwhile-moving-output\nline-2:after-move\nline-3:done\n"
    );
    let final_warden_state = warden2.session_state(session_id).unwrap();
    assert_eq!(
        final_warden_state.received_stdin,
        b"line-1:hello\nline-2:after-move\nline-3:done\n"
    );
}

// ---------------------------------------------------------------------------
// 10. Built-in benchmark & CLI verification test
// ---------------------------------------------------------------------------

#[test]
fn t7_t10_benchmarks_and_cli_smoke() {
    // 1. Stateless L3/L4 router throughput
    let router_res = benchmark_router_throughput(50_000, 1_200);
    assert_eq!(router_res.packets, 50_000);
    assert!(router_res.mpps > 0.0 && router_res.gbps > 0.0);
    println!(
        "[bench] stateless router: {:.3} Mpps, {:.3} Gbps, {:.1} ns/pkt (pkt={} B)",
        router_res.mpps, router_res.gbps, router_res.ns_per_packet, router_res.packet_bytes
    );

    // 2. Shared-IPv4 SNI TCP proxy overhead
    let sni_res = benchmark_sni_proxy_overhead(20, 4096).unwrap();
    assert_eq!(sni_res.connections, 20);
    assert!(sni_res.avg_conn_setup_and_splice_us > 0.0);
    println!(
        "[bench] sni proxy: conns={} avg={:.1} us p50={:.1} us p99={:.1} us {:.2} Mbps",
        sni_res.connections,
        sni_res.avg_conn_setup_and_splice_us,
        sni_res.p50_us,
        sni_res.p99_us,
        sni_res.aggregate_mbps
    );

    // 3. T10 Decision 7 empirical port-block strategy benchmark across all 18 cells x 3 strategies = 54 rows!
    let report = run_decision7_benchmark(BenchmarkProfile::Quick);
    assert_eq!(report.rows.len(), 54);

    // Verify fundamental empirical relationships at 50k/s, 10% egress, 60s lifetime:
    let find_row = |strat: AllocationStrategy| {
        report
            .rows
            .iter()
            .find(|r| {
                r.workload.create_rate_per_sec == 50_000
                    && (r.workload.egress_fraction - 0.10).abs() < 1e-6
                    && r.workload.lifetime_secs == 60
                    && r.strategy == strat
            })
            .expect("missing 50k/10%/60s cell")
    };
    let pt = find_row(AllocationStrategy::PlacementTime);
    let ff = find_row(AllocationStrategy::FirstFlow);
    let lc = find_row(AllocationStrategy::LeasedChunkDetachOnMove);

    // At 10% egress & 60s lifetime, First-Flow and Leased-Chunk use dramatically fewer IPv4s than Placement-Time!
    assert!(ff.peak_ipv4_addresses * 4 < pt.peak_ipv4_addresses);
    assert!(lc.peak_ipv4_addresses * 3 < pt.peak_ipv4_addresses);
    // Leased-Chunk uses dramatically fewer consensus writes/sec than First-Flow!
    assert!(lc.consensus_writes_per_sec * 5.0 < ff.consensus_writes_per_sec);
    // Placement-Time and Leased-Chunk have 0 ms modeled consensus RTT on first-flow p50; First-Flow pays consensus RTT!
    assert!(pt.modeled_first_flow_p50_ms < 0.5);
    assert!(lc.modeled_first_flow_p50_ms < 0.5);
    assert!(ff.modeled_first_flow_p50_ms >= report.consensus_p50_rtt_ms);
    // Leased-Chunk keeps the edge routing table far smaller than per-block tables!
    assert!(lc.edge_table_entries * 4 < ff.edge_table_entries);

    // 4. Verify CLI `run_cli` help and bounded daemon run.
    run_cli(&["--help".into()]).unwrap();
    run_cli(&["run".into(), "--run-ms".into(), "20".into()]).unwrap();
}
