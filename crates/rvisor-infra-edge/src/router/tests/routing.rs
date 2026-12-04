use std::net::{Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::blackout::{DEFAULT_DATA_PREFIX_48, derive_sandbox_ipv6};
use crate::router::*;
use crate::tunnel::{
    MovedPayload, TunnelFlags, TunnelHeader, TunnelMessageType, decode_intra_region_frame,
    encode_intra_region_frame_into,
};

#[test]
fn edge_ingress_config_validate_rejects_overlapping_prefixes_and_mismatched_addr() {
    let mut cfg = EdgeRouterConfig::default();
    assert!(cfg.validate().is_ok());

    cfg.edge_ingress_addr = Some(Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1));
    assert!(cfg.validate().is_ok());

    let mut bad_addr = cfg.clone();
    bad_addr.edge_ingress_addr = Some(Ipv6Addr::new(0xfd00, 0x7276, 0x0009, 0, 0, 0, 0, 1));
    assert!(bad_addr.validate().is_err());

    let mut dup_data = cfg.clone();
    dup_data.edge_ingress_prefix_48 = dup_data.data_prefix_48;
    assert!(dup_data.validate().is_err());

    let mut dup_ctrl = cfg.clone();
    dup_ctrl.edge_ingress_prefix_48 = dup_ctrl.control_prefix_48;
    assert!(dup_ctrl.validate().is_err());
}

#[test]
fn route_edge_ingress_packet_routes_to_located_worker_and_internet_path_drops_data_prefix() {
    let job_id = JobId::new(3, 77);
    let sandbox_ip = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id);
    let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
    let other_src = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 2);
    let worker_addr: SocketAddr = "127.0.0.1:41000".parse().unwrap();
    let key = [0x44u8; 32];

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_location(
        job_id,
        LookupResult::Found(SandboxLocation {
            job_id,
            worker_id: 9,
            worker_addr,
            epoch: PlacementEpoch(5),
            network_id: 555,
            region_id: 1,
        }),
    );

    let mut router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            edge_ingress_addr: Some(ingress_addr),
            intra_region_key: Some(key),
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir.clone(),
    );
    let now = Instant::now();

    // 1. Valid packet from ingress_addr -> sandbox data IP routes with EDGE_INGRESS.
    let pkt = crate::packet::build_ipv6_packet(
        ingress_addr,
        sandbox_ip,
        crate::packet::IPPROTO_TCP,
        &[0u8; 20],
    );
    let mut frame = Vec::new();
    let outcome = router
        .route_edge_ingress_packet_fast(&pkt, now, &mut frame)
        .expect("edge ingress should claim data_prefix_48 destination");
    assert_eq!(
        outcome,
        FastRouteOutcome::ForwardToWorker {
            worker_id: 9,
            worker_addr,
            job_id,
            epoch: PlacementEpoch(5),
        }
    );
    let (hdr, inner) = decode_intra_region_frame(&frame, Some(&key)).unwrap();
    assert_eq!(hdr.msg_type, TunnelMessageType::Data);
    assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
    assert!(hdr.flags.contains(TunnelFlags::AUTHENTICATED));
    assert_eq!(hdr.job_id, job_id);
    assert_eq!(hdr.network_id, 555);
    assert_eq!(hdr.epoch, PlacementEpoch(5));
    assert_eq!(inner, pkt.as_slice());
    assert_eq!(router.metrics().edge_ingress_routed, 1);

    // 2. Packet to data_prefix_48 from any other source is dropped with its own drop reason.
    let wrong_src_pkt = crate::packet::build_ipv6_packet(
        other_src,
        sandbox_ip,
        crate::packet::IPPROTO_TCP,
        &[0u8; 20],
    );
    let drop_outcome = router
        .route_edge_ingress_packet_fast(&wrong_src_pkt, now, &mut frame)
        .expect("edge ingress must handle data_prefix_48 destination");
    assert_eq!(
        drop_outcome,
        FastRouteOutcome::Dropped(DropReason::InvalidEdgeIngressSource)
    );
    assert_eq!(router.metrics().edge_ingress_source_drops, 1);

    // 3. IPv4 packets, short packets, and IPv6 packets to non-data-prefix destinations
    // return None so existing routing handles them without a second parse.
    let v4_pkt = crate::packet::build_ipv4_tcp_packet(
        Ipv4Addr::new(198, 51, 100, 1),
        Ipv4Addr::new(203, 0, 113, 10),
        40000,
        443,
        1,
        0,
        0x02,
        &DEFAULT_DATA_PREFIX_48,
    );
    assert!(
        router
            .route_edge_ingress_packet_fast(&v4_pkt, now, &mut frame)
            .is_none()
    );
    assert!(
        router
            .route_edge_ingress_packet_fast(&pkt[..39], now, &mut frame)
            .is_none()
    );
    let external_v6: Ipv6Addr = "2001:db8::99".parse().unwrap();
    let ext_pkt = crate::packet::build_ipv6_packet(
        ingress_addr,
        external_v6,
        crate::packet::IPPROTO_TCP,
        &[0u8; 20],
    );
    assert!(
        router
            .route_edge_ingress_packet_fast(&ext_pkt, now, &mut frame)
            .is_none()
    );

    // 4. Internet-facing path MUST STILL drop a data-prefix destination.
    assert_eq!(
        router.route_internet_packet(&pkt, now),
        RouteAction::Dropped(DropReason::DedicatedIpNotFound)
    );
    assert_eq!(
        router.route_internet_packet_fast(&pkt, now, &mut frame),
        FastRouteOutcome::Dropped(DropReason::DedicatedIpNotFound)
    );

    // 5. EdgeUdpNode internet socket also drops a data-prefix destination.
    let worker_sink = UdpSocket::bind("127.0.0.1:0").unwrap();
    worker_sink
        .set_read_timeout(Some(Duration::from_millis(80)))
        .unwrap();
    dir.set_location(
        job_id,
        LookupResult::Found(SandboxLocation {
            job_id,
            worker_id: 9,
            worker_addr: worker_sink.local_addr().unwrap(),
            epoch: PlacementEpoch(5),
            network_id: 555,
            region_id: 1,
        }),
    );
    let udp_router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            edge_ingress_addr: Some(ingress_addr),
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir.clone(),
    );
    let mut udp_node = EdgeUdpNode::spawn(
        udp_router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .unwrap();
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    sender.send_to(&pkt, udp_node.internet_addr()).unwrap();
    let mut sink_buf = [0u8; 256];
    assert!(
        worker_sink.recv_from(&mut sink_buf).is_err(),
        "EdgeUdpNode internet path must not forward data-prefix packets"
    );
    udp_node.shutdown();

    // 6. edge_ingress_addr: None disables edge-ingress routing completely.
    let mut disabled_router =
        EdgeRouter::new(EdgeRouterConfig::default(), dir.clone(), dir.clone(), dir);
    assert!(
        disabled_router
            .route_edge_ingress_packet_fast(&pkt, now, &mut frame)
            .is_none()
    );
}

#[test]
fn worker_edge_ingress_reply_validation() {
    let job_a = JobId::new(1, 10);
    let job_b = JobId::new(1, 20);
    let ip_a = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_a);
    let ip_b = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_b);
    let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 7);
    let other_edge = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 8);
    let key = [0x66u8; 32];

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let mut router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            edge_ingress_addr: Some(ingress_addr),
            intra_region_key: Some(key),
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir.clone(),
    );
    let now = Instant::now();

    let encode_reply = |job_id: JobId, flags: TunnelFlags, inner: &[u8]| {
        let hdr = TunnelHeader::data(
            job_id,
            100,
            PlacementEpoch(1),
            1,
            1,
            flags,
            inner.len() as u32,
        );
        let mut out = Vec::new();
        encode_intra_region_frame_into(&hdr, inner, Some(&key), &mut out).unwrap();
        out
    };

    // 1. Right job_id, right inner source, right inner destination, EDGE_INGRESS set -> accepted.
    use rvisor_worker_switch::{build_ipv6_tcp_packet, tcp_flags};
    let tcp = |src, dst, flags, data: &[u8]| {
        build_ipv6_tcp_packet(src, dst, 80, 40000, 1, 2, flags, 1024, data)
    };
    let good_inner = tcp(ip_a, ingress_addr, tcp_flags::ACK, b"reply");
    let good_frame = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &good_inner);
    assert_eq!(
        router.handle_worker_frame(&good_frame, now),
        WorkerControlAction::EmitEdgeIngressReply {
            payload: good_inner.clone(),
        }
    );
    assert_eq!(router.metrics().edge_ingress_replies_accepted, 1);
    assert_eq!(router.metrics().edge_ingress_reply_drops, 0);

    // 2. Wrong job_id (header claims job_b, inner source is job_a) -> dropped.
    let wrong_job = encode_reply(job_b, TunnelFlags::EDGE_INGRESS, &good_inner);
    assert_eq!(
        router.handle_worker_frame(&wrong_job, now),
        WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
    );
    assert_eq!(router.metrics().edge_ingress_reply_drops, 1);

    // 3. Wrong inner source (ip_b under job_a) -> dropped.
    let wrong_src_inner = tcp(ip_b, ingress_addr, tcp_flags::ACK, b"reply");
    let wrong_src = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &wrong_src_inner);
    assert_eq!(
        router.handle_worker_frame(&wrong_src, now),
        WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
    );
    assert_eq!(router.metrics().edge_ingress_reply_drops, 2);

    // 4. Wrong inner destination (another edge's address) -> dropped.
    let wrong_dst_inner = tcp(ip_a, other_edge, tcp_flags::ACK, b"reply");
    let wrong_dst = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &wrong_dst_inner);
    assert_eq!(
        router.handle_worker_frame(&wrong_dst, now),
        WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
    );
    assert_eq!(router.metrics().edge_ingress_reply_drops, 3);

    // 5. IPv4 inner packet carrying EDGE_INGRESS -> dropped.
    let ipv4_inner = crate::packet::build_ipv4_tcp_packet(
        Ipv4Addr::new(198, 51, 100, 10),
        Ipv4Addr::new(203, 0, 113, 1),
        80,
        40000,
        1,
        2,
        0x10,
        &[],
    );
    let v4_frame = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &ipv4_inner);
    assert_eq!(
        router.handle_worker_frame(&v4_frame, now),
        WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
    );
    assert_eq!(router.metrics().edge_ingress_reply_drops, 4);

    // 6. Flag missing -> handled as today (EmitToInternet; outbound ownership still rejects it).
    let unflagged = encode_reply(job_a, TunnelFlags::EGRESS_OUTBOUND, &good_inner);
    assert_eq!(
        router.handle_worker_frame(&unflagged, now),
        WorkerControlAction::EmitToInternet {
            payload: good_inner.clone(),
        }
    );
    assert!(
        !crate::tun_uplink::validate_outbound_egress_ownership(
            job_a,
            &good_inner,
            dir.as_ref(),
            Some(dir.as_ref()),
        ),
        "unflagged private-IPv6 reply must still be rejected by outbound ownership check"
    );

    let invoking_packet = tcp(ingress_addr, ip_a, tcp_flags::ACK, b"request");
    let mut wrong_version = invoking_packet.clone();
    wrong_version[0] = 0x40;
    let unrelated = tcp(other_edge, ip_b, tcp_flags::ACK, b"request");
    let quoted_icmp = |kind| {
        crate::packet::build_ipv6_packet(
            ingress_addr,
            ip_a,
            crate::packet::IPPROTO_ICMPV6,
            &[kind, 0, 0, 0, 0, 0, 0, 0],
        )
    };
    let icmp = |kind, quote: &[u8], len| {
        use rvisor_kernel_net::wire::{icmpv6_checksum, ip::IpAddrBytes};

        let mut msg = vec![kind, 0, 0, 0, 0, 0, 0, 0];
        if kind == 2 {
            msg[4..8].copy_from_slice(&1280u32.to_be_bytes());
        }
        msg.extend_from_slice(quote);
        msg.truncate(len);
        let sum = icmpv6_checksum(
            &IpAddrBytes::from_v6(ip_a),
            &IpAddrBytes::from_v6(ingress_addr),
            &msg,
        );
        msg[2..4].copy_from_slice(&sum.to_be_bytes());
        crate::packet::build_ipv6_packet(ip_a, ingress_addr, crate::packet::IPPROTO_ICMPV6, &msg)
    };
    for inner in [
        tcp(ip_a, ingress_addr, tcp_flags::SYN, &[]),
        rvisor_worker_switch::build_ipv6_udp_packet(ip_a, ingress_addr, 80, 40000, b"udp"),
        icmp(128, &[], 8),
        icmp(129, &[], 8),
        icmp(2, &[], 4),
        icmp(2, &[], 5),
        icmp(2, &[], 6),
        icmp(2, &[], 7),
        icmp(2, &[], 8),
        icmp(2, &invoking_packet, 8 + 39),
        icmp(2, &wrong_version, 8 + 40),
        icmp(2, &unrelated, 8 + 60),
        icmp(2, &tcp(other_edge, ip_a, tcp_flags::ACK, &[]), 8 + 40),
        icmp(2, &tcp(ingress_addr, ip_b, tcp_flags::ACK, &[]), 8 + 40),
        icmp(2, &quoted_icmp(1), 8 + 41),
        icmp(2, &quoted_icmp(137), 8 + 41),
    ] {
        let before = router.metrics().edge_ingress_reply_drops;
        let frame = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &inner);
        assert_eq!(
            router.handle_worker_frame(&frame, now),
            WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
        );
        assert_eq!(router.metrics().edge_ingress_reply_drops, before + 1);
    }
    for inner in [
        tcp(ip_a, ingress_addr, tcp_flags::SYN | tcp_flags::ACK, &[]),
        tcp(ip_a, ingress_addr, tcp_flags::FIN, &[]),
        tcp(ip_a, ingress_addr, tcp_flags::RST, &[]),
        icmp(1, &invoking_packet, 8 + 40),
        icmp(2, &invoking_packet, 8 + 40),
        icmp(2, &invoking_packet, 8 + invoking_packet.len()),
        icmp(2, &quoted_icmp(1), 8 + 40),
        icmp(2, &quoted_icmp(128), 8 + 41),
        icmp(3, &invoking_packet, 8 + 40),
        icmp(4, &invoking_packet, 8 + 40),
    ] {
        let frame = encode_reply(job_a, TunnelFlags::EDGE_INGRESS, &inner);
        assert_eq!(
            router.handle_worker_frame(&frame, now),
            WorkerControlAction::EmitEdgeIngressReply { payload: inner }
        );
    }

    // 7. edge_ingress_addr: None -> EDGE_INGRESS reply is dropped and counted.
    let mut disabled = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            edge_ingress_addr: None,
            intra_region_key: Some(key),
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir,
    );
    assert_eq!(
        disabled.handle_worker_frame(&good_frame, now),
        WorkerControlAction::Dropped(DropReason::InvalidEdgeIngressReply)
    );
    assert_eq!(disabled.metrics().edge_ingress_reply_drops, 1);
}

#[test]
fn edge_ingress_remote_region_dropped_without_hairpin() {
    let job_id = JobId::new(2, 101);
    let sandbox_ip = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id);
    let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
    let key = [0x44u8; 32];

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_location(
        job_id,
        LookupResult::Found(SandboxLocation {
            job_id,
            worker_id: 22,
            worker_addr: "127.0.0.1:42000".parse().unwrap(),
            epoch: PlacementEpoch(3),
            network_id: 777,
            region_id: 2,
        }),
    );

    let mut router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            edge_ingress_addr: Some(ingress_addr),
            intra_region_key: Some(key),
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir,
    );
    // Configure a valid remote hairpin peer for region 2 so hairpin would succeed if allowed.
    router
        .try_add_remote_region_peer(RemoteRegionPeer {
            region_id: 2,
            peer_edge_addr: "127.0.0.1:49000".parse().unwrap(),
            key_id: 1,
            tx_key: [0x11u8; 32],
            rx_key: [0x22u8; 32],
        })
        .unwrap();

    let pkt = crate::packet::build_ipv6_packet(
        ingress_addr,
        sandbox_ip,
        crate::packet::IPPROTO_TCP,
        &[0u8; 20],
    );
    let now = Instant::now();
    let mut frame = Vec::new();
    let outcome = router
        .route_edge_ingress_packet_fast(&pkt, now, &mut frame)
        .expect("edge ingress should handle data_prefix_48 destination");
    assert_eq!(
        outcome,
        FastRouteOutcome::Dropped(DropReason::EdgeIngressRemoteRegion)
    );
    assert!(frame.is_empty(), "remote edge ingress must not be sealed");
    assert_eq!(router.metrics().edge_ingress_remote_region_drops, 1);
    assert_eq!(router.metrics().hairpin_return_sent, 0);
    assert_eq!(router.metrics().edge_ingress_routed, 0);
}

#[test]
fn edge_ingress_held_then_resolved_local_preserves_flag() {
    let job_poll = JobId::new(1, 201);
    let job_moved = JobId::new(1, 202);
    let ip_poll = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_poll);
    let ip_moved = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_moved);
    let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 3);
    let worker_addr: SocketAddr = "127.0.0.1:41050".parse().unwrap();
    let key = [0x55u8; 32];

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_location(job_poll, LookupResult::Pending);
    dir.set_location(job_moved, LookupResult::Pending);

    let mut router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            edge_ingress_addr: Some(ingress_addr),
            intra_region_key: Some(key),
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir.clone(),
    );
    let now = Instant::now();

    // 1. Hold via pending lookup, then resolve locally via poll_pending_holds.
    let pkt_poll = crate::packet::build_ipv6_packet(
        ingress_addr,
        ip_poll,
        crate::packet::IPPROTO_TCP,
        &[0u8; 20],
    );
    let mut scratch = Vec::new();
    assert_eq!(
        router.route_edge_ingress_packet_fast(&pkt_poll, now, &mut scratch),
        Some(FastRouteOutcome::Held(HoldKey::SandboxLocation(job_poll)))
    );
    assert_eq!(router.metrics().packets_held, 1);
    assert_eq!(router.metrics().edge_ingress_routed, 0);

    dir.set_location(
        job_poll,
        LookupResult::Found(SandboxLocation {
            job_id: job_poll,
            worker_id: 11,
            worker_addr,
            epoch: PlacementEpoch(2),
            network_id: 300,
            region_id: 1,
        }),
    );
    let released = router.poll_pending_holds(now + Duration::from_millis(1));
    assert_eq!(released.len(), 1);
    match &released[0] {
        RouteAction::ForwardToWorker {
            worker_id,
            worker_addr: dst,
            job_id,
            epoch,
            frame,
        } => {
            assert_eq!(*worker_id, 11);
            assert_eq!(*dst, worker_addr);
            assert_eq!(*job_id, job_poll);
            assert_eq!(*epoch, PlacementEpoch(2));
            let (hdr, inner) = decode_intra_region_frame(frame, Some(&key)).unwrap();
            assert_eq!(hdr.msg_type, TunnelMessageType::Data);
            assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
            assert!(hdr.flags.contains(TunnelFlags::AUTHENTICATED));
            assert_eq!(hdr.job_id, job_poll);
            assert_eq!(hdr.network_id, 300);
            assert_eq!(hdr.epoch, PlacementEpoch(2));
            assert_eq!(inner, pkt_poll.as_slice());
        }
        other => panic!("expected ForwardToWorker, got {other:?}"),
    }
    assert_eq!(router.metrics().held_packets_delivered, 1);
    assert_eq!(router.metrics().edge_ingress_remote_region_drops, 0);

    // 2. Hold via pending lookup, then resolve locally via Moved -> release_held_for_sandbox.
    let pkt_moved = crate::packet::build_ipv6_packet(
        ingress_addr,
        ip_moved,
        crate::packet::IPPROTO_TCP,
        &[0u8; 20],
    );
    assert_eq!(
        router.route_edge_ingress_packet_fast(&pkt_moved, now, &mut scratch),
        Some(FastRouteOutcome::Held(HoldKey::SandboxLocation(job_moved)))
    );
    let moved_payload = MovedPayload {
        new_worker_id: 12,
        new_epoch: PlacementEpoch(4),
        new_region_id: 1,
        new_worker_addr: worker_addr,
    }
    .encode();
    let moved_hdr = TunnelHeader {
        version: crate::tunnel::TUNNEL_PROTOCOL_VERSION,
        msg_type: TunnelMessageType::Moved,
        flags: TunnelFlags::NONE,
        job_id: job_moved,
        src_region_id: 1,
        dst_region_id: 1,
        network_id: 301,
        epoch: PlacementEpoch(4),
        payload_len: moved_payload.len() as u32,
    };
    let mut moved_wire = Vec::new();
    encode_intra_region_frame_into(&moved_hdr, &moved_payload, Some(&key), &mut moved_wire)
        .unwrap();
    match router.handle_worker_frame(&moved_wire, now + Duration::from_millis(1)) {
        WorkerControlAction::MovedApplied {
            job_id,
            new_worker_id,
            new_epoch,
            released_actions,
        } => {
            assert_eq!(job_id, job_moved);
            assert_eq!(new_worker_id, 12);
            assert_eq!(new_epoch, PlacementEpoch(4));
            assert_eq!(released_actions.len(), 1);
            match &released_actions[0] {
                RouteAction::ForwardToWorker { frame, .. } => {
                    let (hdr, inner) = decode_intra_region_frame(frame, Some(&key)).unwrap();
                    assert!(hdr.flags.contains(TunnelFlags::EDGE_INGRESS));
                    assert_eq!(hdr.job_id, job_moved);
                    assert_eq!(hdr.epoch, PlacementEpoch(4));
                    assert_eq!(inner, pkt_moved.as_slice());
                }
                other => panic!("expected ForwardToWorker, got {other:?}"),
            }
        }
        other => panic!("expected MovedApplied, got {other:?}"),
    }
    assert_eq!(router.metrics().held_packets_delivered, 2);
    assert_eq!(router.metrics().edge_ingress_remote_region_drops, 0);
}

#[test]
fn edge_ingress_held_then_resolved_remote_dropped() {
    let job_poll = JobId::new(2, 301);
    let job_moved = JobId::new(2, 302);
    let ip_poll = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_poll);
    let ip_moved = derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_moved);
    let ingress_addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 4);
    let key = [0x66u8; 32];

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_location(job_poll, LookupResult::Pending);
    dir.set_location(job_moved, LookupResult::Pending);

    let mut router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            edge_ingress_addr: Some(ingress_addr),
            intra_region_key: Some(key),
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir.clone(),
    );
    router
        .try_add_remote_region_peer(RemoteRegionPeer {
            region_id: 2,
            peer_edge_addr: "127.0.0.1:49001".parse().unwrap(),
            key_id: 1,
            tx_key: [0x33u8; 32],
            rx_key: [0x44u8; 32],
        })
        .unwrap();
    let now = Instant::now();

    // 1. Hold via pending lookup, then resolve to remote region via poll_pending_holds.
    let pkt_poll = crate::packet::build_ipv6_packet(
        ingress_addr,
        ip_poll,
        crate::packet::IPPROTO_TCP,
        &[0u8; 20],
    );
    let mut scratch = Vec::new();
    assert_eq!(
        router.route_edge_ingress_packet_fast(&pkt_poll, now, &mut scratch),
        Some(FastRouteOutcome::Held(HoldKey::SandboxLocation(job_poll)))
    );
    dir.set_location(
        job_poll,
        LookupResult::Found(SandboxLocation {
            job_id: job_poll,
            worker_id: 31,
            worker_addr: "127.0.0.1:42050".parse().unwrap(),
            epoch: PlacementEpoch(2),
            network_id: 400,
            region_id: 2,
        }),
    );
    let released = router.poll_pending_holds(now + Duration::from_millis(1));
    assert!(
        released.is_empty(),
        "held remote edge ingress must not be emitted or hairpinned"
    );
    assert_eq!(router.metrics().edge_ingress_remote_region_drops, 1);
    assert_eq!(router.metrics().hairpin_return_sent, 0);
    assert_eq!(router.metrics().edge_ingress_routed, 0);
    assert_eq!(router.metrics().held_packets_delivered, 0);

    // 2. Hold via pending lookup, then resolve to remote region via Moved -> release_held_for_sandbox.
    let pkt_moved = crate::packet::build_ipv6_packet(
        ingress_addr,
        ip_moved,
        crate::packet::IPPROTO_TCP,
        &[0u8; 20],
    );
    assert_eq!(
        router.route_edge_ingress_packet_fast(&pkt_moved, now, &mut scratch),
        Some(FastRouteOutcome::Held(HoldKey::SandboxLocation(job_moved)))
    );
    let moved_payload = MovedPayload {
        new_worker_id: 32,
        new_epoch: PlacementEpoch(5),
        new_region_id: 2,
        new_worker_addr: "127.0.0.1:42051".parse().unwrap(),
    }
    .encode();
    let moved_hdr = TunnelHeader {
        version: crate::tunnel::TUNNEL_PROTOCOL_VERSION,
        msg_type: TunnelMessageType::Moved,
        flags: TunnelFlags::NONE,
        job_id: job_moved,
        src_region_id: 1,
        dst_region_id: 1,
        network_id: 401,
        epoch: PlacementEpoch(5),
        payload_len: moved_payload.len() as u32,
    };
    let mut moved_wire = Vec::new();
    encode_intra_region_frame_into(&moved_hdr, &moved_payload, Some(&key), &mut moved_wire)
        .unwrap();
    match router.handle_worker_frame(&moved_wire, now + Duration::from_millis(1)) {
        WorkerControlAction::MovedApplied {
            released_actions, ..
        } => {
            assert!(
                released_actions.is_empty(),
                "held remote edge ingress released by Moved must be dropped"
            );
        }
        other => panic!("expected MovedApplied, got {other:?}"),
    }
    assert_eq!(router.metrics().edge_ingress_remote_region_drops, 2);
    assert_eq!(router.metrics().hairpin_return_sent, 0);
    assert_eq!(router.metrics().edge_ingress_routed, 0);
    assert_eq!(router.metrics().held_packets_delivered, 0);
}

#[test]
fn remote_region_peer_and_router_config_debug_redact_secret_keys() {
    let peer = RemoteRegionPeer {
        region_id: 2,
        peer_edge_addr: "127.0.0.1:4502".parse().unwrap(),
        key_id: 7,
        tx_key: [0xAB; 32],
        rx_key: [0xCD; 32],
    };
    let peer_dbg = format!("{peer:?}");
    assert!(
        peer_dbg.contains("<redacted>"),
        "expected <redacted> in RemoteRegionPeer Debug: {peer_dbg}"
    );
    assert!(
        !peer_dbg.contains("171") && !peer_dbg.contains("205"),
        "secret key bytes leaked in RemoteRegionPeer Debug: {peer_dbg}"
    );

    let cfg = EdgeRouterConfig {
        intra_region_key: Some([0xEF; 32]),
        ..EdgeRouterConfig::default()
    };
    let cfg_dbg = format!("{cfg:?}");
    assert!(
        cfg_dbg.contains("<redacted>"),
        "expected <redacted> in EdgeRouterConfig Debug: {cfg_dbg}"
    );
    assert!(
        !cfg_dbg.contains("239"),
        "intra_region_key bytes leaked in EdgeRouterConfig Debug: {cfg_dbg}"
    );

    let unset_dbg = format!("{:?}", EdgeRouterConfig::default());
    assert!(
        unset_dbg.contains("intra_region_key: None"),
        "expected None for unset intra_region_key: {unset_dbg}"
    );
}

#[test]
fn bounded_caches_enforce_cap_sweep_expired_and_preserve_post_eviction_lookup() {
    use std::net::{IpAddr, Ipv4Addr};

    fn make_ipv4_udp(src: Ipv4Addr, dst: Ipv4Addr, sport: u16, dport: u16) -> Vec<u8> {
        let mut pkt = vec![0u8; 28];
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&28u16.to_be_bytes());
        pkt[8] = 64;
        pkt[9] = 17;
        pkt[12..16].copy_from_slice(&src.octets());
        pkt[16..20].copy_from_slice(&dst.octets());
        pkt[20..22].copy_from_slice(&sport.to_be_bytes());
        pkt[22..24].copy_from_slice(&dport.to_be_bytes());
        pkt[24..26].copy_from_slice(&8u16.to_be_bytes());
        pkt
    }

    let shared_ip = Ipv4Addr::new(198, 51, 100, 1);
    let worker_addr: SocketAddr = "127.0.0.1:4100".parse().unwrap();
    let dir = Arc::new(InMemoryDirectory::new(1024, 64));

    for i in 1..=7u32 {
        let job_id = JobId::new(1, u64::from(i));
        let dedicated_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, i as u8));
        dir.set_dedicated_ip(dedicated_ip, LookupResult::Found(job_id));
        dir.set_port_block(shared_ip, (i - 1) as u16, LookupResult::Found(job_id));
        dir.set_location(
            job_id,
            LookupResult::Found(SandboxLocation {
                job_id,
                worker_id: u64::from(i),
                worker_addr,
                epoch: PlacementEpoch(1),
                network_id: u64::from(i),
                region_id: 1,
            }),
        );
    }

    let mut cfg = EdgeRouterConfig {
        cache_ttl: Duration::from_secs(10),
        ..EdgeRouterConfig::default()
    }
    .with_max_cache_entries(4);
    cfg.shared_egress_ips.insert(shared_ip);
    let mut router = EdgeRouter::new(cfg, dir.clone(), dir.clone(), dir.clone());

    let t0 = Instant::now();
    for i in 1..=6u32 {
        let pkt = make_ipv4_udp(
            Ipv4Addr::new(1, 1, 1, 1),
            Ipv4Addr::new(203, 0, 113, i as u8),
            443,
            8080,
        );
        let action = router.route_internet_packet(&pkt, t0 + Duration::from_millis(u64::from(i)));
        assert!(matches!(action, RouteAction::ForwardToWorker { .. }));
    }
    assert!(router.dedicated_cache.len() <= 4);
    assert!(router.location_cache.len() <= 4);
    assert!(router.highest_seen_epoch.len() <= 4);
    let indexed_jobs: usize = router.worker_index.values().map(|s| s.len()).sum();
    assert_eq!(indexed_jobs, router.location_cache.len());

    // Evicted IP (1) must still resolve cleanly from the backing directory.
    let evicted_pkt = make_ipv4_udp(
        Ipv4Addr::new(1, 1, 1, 1),
        Ipv4Addr::new(203, 0, 113, 1),
        443,
        8080,
    );
    assert!(matches!(
        router.route_internet_packet(&evicted_pkt, t0 + Duration::from_millis(7)),
        RouteAction::ForwardToWorker {
            job_id,
            ..
        } if job_id == JobId::new(1, 1)
    ));
    assert!(router.dedicated_cache.len() <= 4);

    // Port-block cache cap + post-eviction lookup.
    for i in 0..6u16 {
        let pkt = make_ipv4_udp(Ipv4Addr::new(1, 1, 1, 1), shared_ip, 443, 1024 + i * 64 + 1);
        let action =
            router.route_internet_packet(&pkt, t0 + Duration::from_millis(10 + u64::from(i)));
        assert!(matches!(action, RouteAction::ForwardToWorker { .. }));
    }
    assert!(router.port_block_cache.len() <= 4);
    let pb0_pkt = make_ipv4_udp(Ipv4Addr::new(1, 1, 1, 1), shared_ip, 443, 1025);
    assert!(matches!(
        router.route_internet_packet(&pb0_pkt, t0 + Duration::from_millis(20)),
        RouteAction::ForwardToWorker {
            job_id,
            ..
        } if job_id == JobId::new(1, 1)
    ));

    // Sweeping expired entries before live ones when at capacity:
    // insert a fresh 7th entry after all 4 cached entries have expired.
    let t_after_ttl = t0 + Duration::from_secs(15);
    let live_pkt = make_ipv4_udp(
        Ipv4Addr::new(1, 1, 1, 1),
        Ipv4Addr::new(203, 0, 113, 7),
        443,
        8080,
    );
    assert!(matches!(
        router.route_internet_packet(&live_pkt, t_after_ttl),
        RouteAction::ForwardToWorker { .. }
    ));
    // All prior entries expired at t_after_ttl, so only the freshly inserted entry remains.
    assert_eq!(router.dedicated_cache.len(), 1);
    assert_eq!(router.location_cache.len(), 1);
}
