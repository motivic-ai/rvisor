use std::collections::HashSet;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::address::{build_ipv6_tcp_packet, build_ipv6_udp_packet, tcp_flags};
use crate::dns::{InMemoryAliasDirectory, MockUpstreamResolver};
use crate::location::{InMemoryLocationDirectory, MeshSet};
use crate::nic::{InMemoryNicPort, NicFrame, WardenNicHandle};
use crate::policy::EgressPolicy;
use crate::ratelimit::RateLimits;
use crate::tunnel::{
    NonceGenerator, TUNNEL_PROTOCOL_VERSION, TunnelCrypto, TunnelFlags, TunnelHeader,
    TunnelMessageType, TunnelTransport, UdpTunnelTransport, encode_tunnel_datagram,
};

use super::*;
use crate::switch::{ManualClock, SandboxRegistration, SwitchConfig};

const INTRA_KEY: [u8; 32] = [0x22; 32];
const INTER_KEY: [u8; 32] = [0x33; 32];
const POLICY_KEY: [u8; 32] = [0x44; 32];

fn make_switch(clock: Arc<ManualClock>, authenticated_edges: HashSet<SocketAddr>) -> Switch {
    let mut cfg = SwitchConfig::new(1, 1, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto.intra_region_key = Some(INTRA_KEY);
    cfg.authenticated_edges = authenticated_edges;
    let transport =
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind test switch tunnel");
    Switch::new(
        cfg,
        Arc::new(transport),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
    )
    .expect("Switch::new")
}

fn register(
    sw: &Switch,
    job_id: JobId,
    tenant_id: u64,
    network_id: u64,
    epoch: PlacementEpoch,
    lease_deadline_ms: u64,
    rate_limits: RateLimits,
) -> (Ipv6Addr, WardenNicHandle) {
    let (port, warden) = InMemoryNicPort::pair(64);
    let ip = sw
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id,
            network_id,
            epoch,
            lease_deadline_ms,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits,
            nic: Arc::new(port),
            imported_state: None,
        })
        .expect("register_sandbox");
    (ip, warden)
}

fn send_tunnel_datagram(
    sender: &UdpTunnelTransport,
    dst: SocketAddr,
    crypto: &TunnelCrypto,
    nonce_gen: &NonceGenerator,
    hdr: TunnelHeader,
    payload: &[u8],
) {
    let wire = encode_tunnel_datagram(hdr, payload, crypto, nonce_gen).expect("encode datagram");
    sender.send_to(dst, &wire).expect("send tunnel datagram");
}

#[test]
fn registration_initializes_activity_and_unregister_marks_handle() {
    let clock = Arc::new(ManualClock::new(1_000));
    let sw = make_switch(Arc::clone(&clock), HashSet::new());
    let id = JobId::new(1, 10);
    let (_ip, _warden) = register(
        &sw,
        id,
        1,
        100,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );

    assert_eq!(sw.activity_clock_now_ms(), 1_000);
    let handle = sw.sandbox_activity_handle(id).expect("handle");
    assert_eq!(handle.job_id(), id);
    assert_eq!(handle.last_active_ms(), 1_000);
    assert_eq!(handle.tx_frames(), 0);
    assert_eq!(handle.rx_frames(), 0);
    assert!(handle.is_registered());
    assert_eq!(
        handle.snapshot(),
        SandboxActivity {
            job_id: id,
            last_active_ms: 1_000,
            tx_frames: 0,
            rx_frames: 0,
        }
    );
    assert_eq!(sw.sandbox_activity(id), Some(handle.snapshot()));
    assert_eq!(sw.sandbox_last_active_ms(id), Some(1_000));
    assert_eq!(sw.sandbox_idle_ms(id), Some(0));

    clock.advance_ms(450);
    assert_eq!(sw.activity_clock_now_ms(), 1_450);
    assert_eq!(sw.sandbox_idle_ms(id), Some(450));
    assert_eq!(handle.idle_ms(1_450), 450);
    assert_eq!(handle.idle_ms(900), 0);

    sw.unregister_sandbox(id).expect("unregister");
    assert!(!handle.is_registered());
    assert_eq!(sw.sandbox_activity(id), None);
    assert!(sw.sandbox_activity_handle(id).is_none());
    assert_eq!(sw.sandbox_last_active_ms(id), None);
    assert_eq!(sw.sandbox_idle_ms(id), None);
}

#[test]
fn local_forwarding_updates_sender_and_receiver_activity() {
    let clock = Arc::new(ManualClock::new(2_000));
    let sw = make_switch(Arc::clone(&clock), HashSet::new());
    let a = JobId::new(1, 1);
    let b = JobId::new(1, 2);
    let (ip_a, warden_a) = register(
        &sw,
        a,
        1,
        10,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    let (ip_b, warden_b) = register(
        &sw,
        b,
        1,
        10,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    let handle_a = sw.sandbox_activity_handle(a).unwrap();
    let handle_b = sw.sandbox_activity_handle(b).unwrap();

    clock.advance_ms(300);
    let pkt1 = build_ipv6_udp_packet(ip_a, ip_b, 4000, 5000, b"hello");
    warden_a.tx_send(NicFrame::new_ip(pkt1)).unwrap();
    assert_eq!(sw.poll_sandbox_tx(), 1);
    let mut rx = Vec::new();
    assert_eq!(warden_b.rx_recv_batch(&mut rx, 8), 1);

    let expected_a = SandboxActivity {
        job_id: a,
        last_active_ms: 2_300,
        tx_frames: 1,
        rx_frames: 0,
    };
    let expected_b = SandboxActivity {
        job_id: b,
        last_active_ms: 2_300,
        tx_frames: 0,
        rx_frames: 1,
    };
    assert_eq!(sw.sandbox_activity(a), Some(expected_a));
    assert_eq!(sw.sandbox_activity(b), Some(expected_b));
    assert_eq!(handle_a.snapshot(), expected_a);
    assert_eq!(handle_b.snapshot(), expected_b);

    clock.advance_ms(700);
    let pkt2 = build_ipv6_udp_packet(ip_b, ip_a, 5000, 4000, b"world");
    warden_b.tx_send(NicFrame::new_ip(pkt2)).unwrap();
    assert_eq!(sw.poll_sandbox_tx(), 1);
    rx.clear();
    assert_eq!(warden_a.rx_recv_batch(&mut rx, 8), 1);

    assert_eq!(handle_a.last_active_ms(), 3_000);
    assert_eq!(handle_a.tx_frames(), 1);
    assert_eq!(handle_a.rx_frames(), 1);
    assert_eq!(handle_b.last_active_ms(), 3_000);
    assert_eq!(handle_b.tx_frames(), 1);
    assert_eq!(handle_b.rx_frames(), 1);
}

#[test]
fn tunnel_rx_edge_ingress_and_egress_return_update_activity() {
    let clock = Arc::new(ManualClock::new(5_000));
    let edge_sock =
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind edge sock");
    let peer_sock =
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind peer sock");
    let sw = make_switch(Arc::clone(&clock), HashSet::from([edge_sock.local_addr()]));

    let dst = JobId::new(2, 1);
    let src = JobId::new(2, 99);
    let (dst_ip, warden_dst) = register(
        &sw,
        dst,
        1,
        42,
        PlacementEpoch(2),
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    let src_ip = sw.address_config().sandbox_ipv6(src);
    let handle = sw.sandbox_activity_handle(dst).unwrap();

    let crypto = TunnelCrypto {
        inter_region_key: INTER_KEY,
        inter_region_key_id: 0,
        intra_region_key: Some(INTRA_KEY),
    };
    let nonce_gen = NonceGenerator::new();

    // 1. Normal peer tunnel Data datagram.
    clock.advance_ms(200);
    let data_pkt = build_ipv6_udp_packet(src_ip, dst_ip, 1234, 5678, b"tunnel-data");
    send_tunnel_datagram(
        &peer_sock,
        sw.local_tunnel_addr(),
        &crypto,
        &nonce_gen,
        TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags: TunnelFlags::NONE,
            job_id: dst,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 42,
            epoch: PlacementEpoch(2),
            payload_len: data_pkt.len() as u32,
        },
        &data_pkt,
    );
    assert_eq!(sw.poll_tunnel_rx(), 1);
    assert_eq!(handle.last_active_ms(), 5_200);
    assert_eq!(handle.rx_frames(), 1);

    // 2. Authenticated EDGE_INGRESS datagram.
    clock.advance_ms(300);
    let edge_src_ip = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
    let edge_pkt = build_ipv6_tcp_packet(
        edge_src_ip,
        dst_ip,
        40_000,
        8080,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    send_tunnel_datagram(
        &edge_sock,
        sw.local_tunnel_addr(),
        &crypto,
        &nonce_gen,
        TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags: TunnelFlags::EDGE_INGRESS,
            job_id: dst,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 42,
            epoch: PlacementEpoch(2),
            payload_len: edge_pkt.len() as u32,
        },
        &edge_pkt,
    );
    assert_eq!(sw.poll_tunnel_rx(), 1);
    assert_eq!(handle.last_active_ms(), 5_500);
    assert_eq!(handle.rx_frames(), 2);

    // 3. Egress return frame via deliver_egress_return.
    clock.advance_ms(400);
    let ret_pkt = build_ipv6_udp_packet(src_ip, dst_ip, 443, 55_000, b"egress-ret");
    sw.deliver_egress_return(dst, NicFrame::new_ip(ret_pkt))
        .expect("deliver_egress_return");
    assert_eq!(handle.last_active_ms(), 5_900);
    assert_eq!(handle.rx_frames(), 3);

    let mut rx = Vec::new();
    assert_eq!(warden_dst.rx_recv_batch(&mut rx, 8), 3);

    // 4. Buffered move-in frame delivered on attach_moved_sandbox.
    clock.advance_ms(500);
    let moved = JobId::new(2, 77);
    let moved_ip = sw.address_config().sandbox_ipv6(moved);
    sw.prepare_move_in(moved, PlacementEpoch(3), 42, 0, MeshSet::EMPTY, None)
        .expect("prepare_move_in");
    let move_pkt = build_ipv6_udp_packet(src_ip, moved_ip, 9000, 9001, b"buffered");
    send_tunnel_datagram(
        &peer_sock,
        sw.local_tunnel_addr(),
        &crypto,
        &nonce_gen,
        TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags: TunnelFlags::NONE,
            job_id: moved,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 42,
            epoch: PlacementEpoch(3),
            payload_len: move_pkt.len() as u32,
        },
        &move_pkt,
    );
    assert_eq!(sw.poll_tunnel_rx(), 1);

    clock.advance_ms(100);
    let (port, _warden_moved) = InMemoryNicPort::pair(16);
    let summary = sw
        .attach_moved_sandbox(SandboxRegistration {
            job_id: moved,
            tenant_id: 1,
            network_id: 42,
            epoch: PlacementEpoch(3),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .expect("attach_moved_sandbox");
    assert_eq!(summary.delivered_buffered_frames, 1);
    assert_eq!(
        sw.sandbox_activity(moved),
        Some(SandboxActivity {
            job_id: moved,
            last_active_ms: 6_500,
            tx_frames: 0,
            rx_frames: 1,
        })
    );
}

#[test]
fn dropped_and_control_frames_do_not_update_activity() {
    let clock = Arc::new(ManualClock::new(10_000));
    let edge_sock =
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind edge sock");
    let peer_sock =
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind peer sock");
    let sw = make_switch(Arc::clone(&clock), HashSet::from([edge_sock.local_addr()]));

    let victim = JobId::new(1, 1);
    let other_tenant = JobId::new(1, 2);
    let (victim_ip, warden_victim) = register(
        &sw,
        victim,
        1,
        10,
        PlacementEpoch(5),
        20_000,
        RateLimits::UNLIMITED,
    );
    let (other_ip, warden_other) = register(
        &sw,
        other_tenant,
        2,
        20,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    let victim_handle = sw.sandbox_activity_handle(victim).unwrap();

    let good_crypto = TunnelCrypto {
        inter_region_key: INTER_KEY,
        inter_region_key_id: 0,
        intra_region_key: Some(INTRA_KEY),
    };
    let bad_crypto = TunnelCrypto {
        inter_region_key: INTER_KEY,
        inter_region_key_id: 0,
        intra_region_key: Some([0x99; 32]),
    };
    let nonce_gen = NonceGenerator::new();

    let remote_ip = sw.address_config().sandbox_ipv6(JobId::new(9, 9));
    let payload = build_ipv6_udp_packet(remote_ip, victim_ip, 1000, 2000, b"probe");

    // 1. Unauthenticated / invalid crypto tunnel datagram.
    clock.advance_ms(500);
    send_tunnel_datagram(
        &peer_sock,
        sw.local_tunnel_addr(),
        &bad_crypto,
        &nonce_gen,
        TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags: TunnelFlags::NONE,
            job_id: victim,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 10,
            epoch: PlacementEpoch(5),
            payload_len: payload.len() as u32,
        },
        &payload,
    );
    assert_eq!(sw.poll_tunnel_rx(), 1);
    assert_eq!(victim_handle.last_active_ms(), 10_000);
    assert_eq!(victim_handle.rx_frames(), 0);

    // 2. Cross-tenant tunnel datagram.
    clock.advance_ms(500);
    send_tunnel_datagram(
        &peer_sock,
        sw.local_tunnel_addr(),
        &good_crypto,
        &nonce_gen,
        TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags: TunnelFlags::NONE,
            job_id: victim,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 999,
            epoch: PlacementEpoch(5),
            payload_len: payload.len() as u32,
        },
        &payload,
    );
    assert_eq!(sw.poll_tunnel_rx(), 1);
    assert_eq!(victim_handle.last_active_ms(), 10_000);
    assert_eq!(victim_handle.rx_frames(), 0);

    // 3. Cross-tenant local packet must not update victim RX activity.
    clock.advance_ms(500);
    let cross_local = build_ipv6_udp_packet(other_ip, victim_ip, 3000, 4000, b"xtenant");
    warden_other.tx_send(NicFrame::new_ip(cross_local)).unwrap();
    assert_eq!(sw.poll_sandbox_tx(), 1);
    assert_eq!(victim_handle.last_active_ms(), 10_000);
    assert_eq!(victim_handle.rx_frames(), 0);

    // 4. Stale-epoch tunnel datagram.
    clock.advance_ms(500);
    send_tunnel_datagram(
        &peer_sock,
        sw.local_tunnel_addr(),
        &good_crypto,
        &nonce_gen,
        TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags: TunnelFlags::NONE,
            job_id: victim,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 10,
            epoch: PlacementEpoch(4),
            payload_len: payload.len() as u32,
        },
        &payload,
    );
    assert_eq!(sw.poll_tunnel_rx(), 1);
    assert_eq!(victim_handle.last_active_ms(), 10_000);
    assert_eq!(victim_handle.rx_frames(), 0);

    // 5. Authenticated CONTROL_ENDPOINT probe delivers to NIC but MUST NOT reset idle timer.
    clock.advance_ms(500);
    send_tunnel_datagram(
        &edge_sock,
        sw.local_tunnel_addr(),
        &good_crypto,
        &nonce_gen,
        TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags: TunnelFlags::CONTROL_ENDPOINT,
            job_id: victim,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 10,
            epoch: PlacementEpoch(5),
            payload_len: payload.len() as u32,
        },
        &payload,
    );
    assert_eq!(sw.poll_tunnel_rx(), 1);
    assert_eq!(sw.stats().control_endpoint_delivered, 1);
    assert_eq!(victim_handle.last_active_ms(), 10_000);
    assert_eq!(victim_handle.rx_frames(), 0);

    // 6. Lease-fenced TX and RX (tunnel + egress_return).
    clock.set_ms(20_000);
    let fenced_tx = build_ipv6_udp_packet(victim_ip, remote_ip, 5000, 6000, b"fenced-tx");
    warden_victim.tx_send(NicFrame::new_ip(fenced_tx)).unwrap();
    assert_eq!(sw.poll_sandbox_tx(), 0);
    send_tunnel_datagram(
        &peer_sock,
        sw.local_tunnel_addr(),
        &good_crypto,
        &nonce_gen,
        TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags: TunnelFlags::NONE,
            job_id: victim,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 10,
            epoch: PlacementEpoch(5),
            payload_len: payload.len() as u32,
        },
        &payload,
    );
    assert_eq!(sw.poll_tunnel_rx(), 1);
    assert!(
        sw.deliver_egress_return(victim, NicFrame::new_ip(payload.clone()))
            .is_err()
    );
    assert_eq!(victim_handle.last_active_ms(), 10_000);
    assert_eq!(victim_handle.tx_frames(), 0);
    assert_eq!(victim_handle.rx_frames(), 0);

    // 7. Rate-limited TX and RX (burst of 1 packet/sec, second packet dropped without updating).
    clock.set_ms(30_000);
    let limited = JobId::new(1, 3);
    let peer_same_net = JobId::new(1, 4);
    let strict_limits = RateLimits {
        bytes_per_sec: 0,
        burst_bytes: 0,
        packets_per_sec: 1,
        burst_packets: 1,
    };
    let (limited_ip, warden_limited) = register(
        &sw,
        limited,
        1,
        10,
        PlacementEpoch(1),
        u64::MAX,
        strict_limits,
    );
    let (peer_ip, warden_peer) = register(
        &sw,
        peer_same_net,
        1,
        10,
        PlacementEpoch(1),
        u64::MAX,
        RateLimits::UNLIMITED,
    );
    let limited_handle = sw.sandbox_activity_handle(limited).unwrap();

    // First TX at t=30_100 consumes the 1-packet TX burst.
    clock.set_ms(30_100);
    let tx_pkt = build_ipv6_udp_packet(limited_ip, peer_ip, 7000, 8000, b"tx1");
    warden_limited
        .tx_send(NicFrame::new_ip(tx_pkt.clone()))
        .unwrap();
    assert_eq!(sw.poll_sandbox_tx(), 1);
    assert_eq!(limited_handle.last_active_ms(), 30_100);
    assert_eq!(limited_handle.tx_frames(), 1);

    // Second TX at t=30_200 is rate-limited (only 100ms elapsed < 1000ms refill) -> no update.
    clock.set_ms(30_200);
    warden_limited.tx_send(NicFrame::new_ip(tx_pkt)).unwrap();
    assert_eq!(sw.poll_sandbox_tx(), 1);
    assert_eq!(limited_handle.last_active_ms(), 30_100);
    assert_eq!(limited_handle.tx_frames(), 1);

    // First RX at t=30_300 consumes the 1-packet RX burst.
    clock.set_ms(30_300);
    let rx_pkt = build_ipv6_udp_packet(peer_ip, limited_ip, 8000, 7000, b"rx1");
    warden_peer
        .tx_send(NicFrame::new_ip(rx_pkt.clone()))
        .unwrap();
    assert_eq!(sw.poll_sandbox_tx(), 1);
    assert_eq!(limited_handle.last_active_ms(), 30_300);
    assert_eq!(limited_handle.rx_frames(), 1);

    // Second RX at t=30_400 (local + tunnel + egress_return) is rate-limited -> no update.
    clock.set_ms(30_400);
    warden_peer
        .tx_send(NicFrame::new_ip(rx_pkt.clone()))
        .unwrap();
    assert_eq!(sw.poll_sandbox_tx(), 1);
    send_tunnel_datagram(
        &peer_sock,
        sw.local_tunnel_addr(),
        &good_crypto,
        &nonce_gen,
        TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags: TunnelFlags::NONE,
            job_id: limited,
            src_region_id: 1,
            dst_region_id: 1,
            network_id: 10,
            epoch: PlacementEpoch(1),
            payload_len: rx_pkt.len() as u32,
        },
        &rx_pkt,
    );
    assert_eq!(sw.poll_tunnel_rx(), 1);
    sw.deliver_egress_return(limited, NicFrame::new_ip(rx_pkt))
        .expect("rate-limited egress return is Ok");
    assert_eq!(limited_handle.last_active_ms(), 30_300);
    assert_eq!(limited_handle.rx_frames(), 1);
}

#[test]
fn sandbox_activity_snapshot_is_sorted_by_job_id() {
    let clock = Arc::new(ManualClock::new(100));
    let sw = make_switch(Arc::clone(&clock), HashSet::new());

    let unsorted = [
        JobId::new(3, 10),
        JobId::new(1, 5),
        JobId::new(3, 2),
        JobId::new(1, 1),
    ];
    let mut _wardens = Vec::new();
    for id in unsorted {
        clock.advance_ms(10);
        let (_ip, warden) = register(
            &sw,
            id,
            1,
            1,
            PlacementEpoch(1),
            u64::MAX,
            RateLimits::UNLIMITED,
        );
        _wardens.push(warden);
    }

    let snap = sw.sandbox_activity_snapshot();
    let ids: Vec<(u16, u64)> = snap
        .iter()
        .map(|a| (a.job_id.shard, a.job_id.sequence))
        .collect();
    assert_eq!(ids, vec![(1, 1), (1, 5), (3, 2), (3, 10)]);
}
