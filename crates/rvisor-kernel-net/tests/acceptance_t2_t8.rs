#![forbid(unsafe_code)]

//! Packages T2, T8, and T10-NAT acceptance test suite for `rvisor-kernel-net`.
//!
//! Covers:
//! 1. UDP & ICMPv4/v6 sockets, automatic echo responder, IPv4 fragment reassembly,
//!    and ICMP error propagation to TCP & connected UDP sockets.
//! 2. Egress port-block NAT (`PlacementRecord::egress_block` layout, TCP/UDP/ICMP Echo,
//!    ICMP quoted-header error reverse-translation, multi-region block coexistence across
//!    live cross-region move, dedicated-ingress bypass, binary NAT snapshots).
//! 3. In-stack split-segment TLS SNI (incl. PQ ClientHello) & HTTP `Host:` domain guardrail.
//! 4. T8 Transient vs Durable snapshots, CoW extent preservation, and `rx_consumer_idx`
//!    batch-boundary zero double-delivery.
//! 5. Hazard B:F5.4 clone eager TCP reset preserving listeners + UDP/ICMP + `sandbox_epoch`
//!    epoll rescan wakes.
//! 6. M8 chained schema upgrades (`V1 -> V2 -> V3`) + pre-activation canary rollback (`V3 -> V2`)
//!    under live traffic + offline snapshot upgrade.
//! 7. `/proc/net/*` & `/proc/sys/net/*` formatters and sysctl tunables.
//! 8. Multi-core concurrent flow-hash-sharded stress test (zero cross-shard deadlocks).

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::thread;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{AF_INET, AF_INET6, MsgFlags, Readiness, SandboxEpoch, net_errno};
use rvisor_kernel_net::addr::{DEFAULT_LOCAL_IPV4, JobId, SandboxNetworkIdentity};
use rvisor_kernel_net::nat::{
    DomainPolicy, EgressPortBlock, NatOutcome, NatTable, NatTableSnapshot,
    build_test_tls_client_hello,
};
use rvisor_kernel_net::stack::{NetStack, SnapshotMode, TEST_PEER_IPV4, TestNet};
use rvisor_kernel_net::tcp::{NetSchemaVersion, SocketAddr, TcpConfig, TcpEngine, TcpState};
use rvisor_kernel_net::wire::icmp::{
    ICMPV4_ECHO_REPLY, ICMPV6_ECHO_REPLY, build_icmp_echo_vec, build_icmp_port_unreach_vec,
    build_icmp_ptb_vec, parse_ip_icmp,
};
use rvisor_kernel_net::wire::ip::{IP_PROTO_UDP, IPV4_FLAG_MF, IpAddrBytes, write_ipv4_header};
use rvisor_kernel_net::wire::nic::{
    ChecksumMode, NIC_FLAG_DEDICATED_INGRESS, NicFrameMeta, SlabTxSink,
};
use rvisor_kernel_net::wire::tcp::{
    TCP_ACK, TCP_FIN, TCP_PSH, TCP_RST, TCP_SYN, TcpOptions, TcpTxParams, build_ip_tcp_vec,
    parse_ip_tcp,
};
use rvisor_kernel_net::wire::udp::{build_ip_udp_vec, parse_ip_udp};

// ============================================================================
// 1. UDP, ICMPv4/v6, Fragment Reassembly & ICMP Error Propagation
// ============================================================================

#[test]
fn t2_udp_ipv4_ipv6_dual_stack_reuseport_peek_trunc_and_port_unreach() {
    let mut net = TestNet::new_default();

    // Dual-stack IPv6 UDP socket receives both IPv6 and IPv4 datagrams.
    let u6 = net.stack.udp_socket(AF_INET6).unwrap();
    net.stack
        .udp_bind(u6, SocketAddr::new(IpAddrBytes::UNSPEC_V6, 5353))
        .unwrap();

    let local_v4 = net.local_v4();
    let pkt_v4 = build_ip_udp_vec(
        &TEST_PEER_IPV4,
        &local_v4,
        40000,
        5353,
        1,
        64,
        b"hello-udp-v4-payload",
        ChecksumMode::Software,
    );
    net.inject_raw(&pkt_v4);
    assert!(net.stack.udp_poll_readiness(u6).contains(Readiness::IN));

    // MSG_PEEK does not consume datagram; short buffer sets MSG_TRUNC.
    let mut small = [0u8; 5];
    let (n_peek, peer_peek, flags_peek) = net
        .stack
        .udp_recvfrom(u6, &mut small, MsgFlags::PEEK | MsgFlags::TRUNC)
        .unwrap();
    assert_eq!(
        n_peek, 20,
        "MSG_TRUNC returns full original datagram length"
    );
    assert_eq!(&small, b"hello");
    assert!(flags_peek.contains(MsgFlags::TRUNC));
    assert_eq!(
        peer_peek.ip,
        IpAddrBytes::to_ipv6_mapped(Ipv4Addr::new(198, 51, 100, 200))
    );

    let mut full = [0u8; 64];
    let (n_full, _, flags_full) = net
        .stack
        .udp_recvfrom(u6, &mut full, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(&full[..n_full], b"hello-udp-v4-payload");
    assert!(flags_full.is_empty());

    // Unbound UDP port triggers automatic ICMPv4 Port Unreachable!
    let unbound_pkt = build_ip_udp_vec(
        &TEST_PEER_IPV4,
        &local_v4,
        40001,
        59999,
        2,
        64,
        b"nobody-here",
        ChecksumMode::Software,
    );
    net.inject_raw(&unbound_pkt);
    let reply = net
        .pop_tx()
        .expect("unbound UDP port must emit ICMP Port Unreachable");
    let icmp = parse_ip_icmp(&reply.bytes, ChecksumMode::Software).unwrap();
    assert_eq!(icmp.icmp_type, 3);
    assert_eq!(icmp.code, 3);
}

#[test]
fn t2_icmp_v4_v6_echo_responder_ping_sockets_and_udp_error_propagation() {
    let mut net = TestNet::new_default();

    // 1. Automatic stack Echo Reply for IPv4 & IPv6 Echo Requests.
    let local_v4 = net.local_v4();
    let req4 = build_icmp_echo_vec(
        &TEST_PEER_IPV4,
        &local_v4,
        false,
        0x1234,
        1,
        10,
        64,
        b"ping4",
        ChecksumMode::Software,
    );
    net.inject_raw(&req4);
    let rep4_frame = net.pop_tx().expect("auto ICMPv4 echo reply");
    let rep4 = parse_ip_icmp(&rep4_frame.bytes, ChecksumMode::Software).unwrap();
    assert_eq!(rep4.icmp_type, ICMPV4_ECHO_REPLY);
    assert_eq!(rep4.echo_id(), 0x1234);
    assert_eq!(rep4.payload, b"ping4");

    let local_v6 = net.local_v6();
    let peer_v6 = IpAddrBytes::v6([0xfd, 0, 0x72, 0x76, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x77]);
    let req6 = build_icmp_echo_vec(
        &peer_v6,
        &local_v6,
        false,
        0x5678,
        2,
        0,
        64,
        b"ping6",
        ChecksumMode::Software,
    );
    net.inject_raw(&req6);
    let rep6_frame = net.pop_tx().expect("auto ICMPv6 echo reply");
    let rep6 = parse_ip_icmp(&rep6_frame.bytes, ChecksumMode::Software).unwrap();
    assert_eq!(rep6.icmp_type, ICMPV6_ECHO_REPLY);
    assert_eq!(rep6.echo_id(), 0x5678);
    assert_eq!(rep6.payload, b"ping6");

    // 2. Unprivileged ICMP ping socket sends Echo Request & receives Echo Reply.
    let ping = net.stack.icmp_socket(AF_INET).unwrap();
    let eid = net.stack.icmp_bind(ping, local_v4, 0x2222).unwrap();
    assert_eq!(eid, 0x2222);
    net.stack
        .icmp_send_echo(ping, TEST_PEER_IPV4, 7, b"hi-ping", net.now_us)
        .unwrap();
    let sent_ping = net.pop_tx().expect("outgoing echo request");
    let parsed_sent = parse_ip_icmp(&sent_ping.bytes, ChecksumMode::Software).unwrap();
    assert_eq!(parsed_sent.echo_id(), 0x2222);
    assert_eq!(parsed_sent.echo_seq(), 7);

    let reply_in = build_icmp_echo_vec(
        &TEST_PEER_IPV4,
        &local_v4,
        true,
        0x2222,
        7,
        11,
        64,
        b"hi-ping",
        ChecksumMode::Software,
    );
    net.inject_raw(&reply_in);
    let rx_msg = net.stack.icmp_recv_echo(ping).unwrap();
    assert_eq!(rx_msg.echo_id, 0x2222);
    assert_eq!(rx_msg.payload, b"hi-ping");

    // 3. Connected UDP socket receives ICMP Port Unreachable -> ECONNREFUSED & ICMP PTB -> EMSGSIZE + PMTU!
    let udp = net.stack.udp_socket(AF_INET).unwrap();
    net.stack
        .udp_connect(udp, SocketAddr::new(TEST_PEER_IPV4, 9999))
        .unwrap();
    net.stack
        .udp_sendto(udp, b"probe", None, net.now_us)
        .unwrap();
    let udp_pkt = net.pop_tx().expect("outgoing UDP");

    // First: ICMP Packet Too Big (mtu = 1200).
    let router = IpAddrBytes::v4(203, 0, 113, 1);
    let ptb = build_icmp_ptb_vec(
        &router,
        &local_v4,
        1200,
        &udp_pkt.bytes,
        ChecksumMode::Software,
    );
    net.inject_raw(&ptb);
    assert_eq!(net.stack.udp_pmtu(udp), Some(1200));
    assert!(net.stack.udp_poll_readiness(udp).contains(Readiness::ERR));
    let mut rbuf = [0u8; 32];
    assert_eq!(
        net.stack
            .udp_recvfrom(udp, &mut rbuf, MsgFlags::EMPTY)
            .unwrap_err(),
        net_errno::EMSGSIZE
    );

    // Second: ICMP Port Unreachable -> ECONNREFUSED!
    let unreach = build_icmp_port_unreach_vec(
        &TEST_PEER_IPV4,
        &local_v4,
        &udp_pkt.bytes,
        ChecksumMode::Software,
    );
    net.inject_raw(&unreach);
    assert_eq!(
        net.stack
            .udp_recvfrom(udp, &mut rbuf, MsgFlags::EMPTY)
            .unwrap_err(),
        net_errno::ECONNREFUSED
    );
}

#[test]
fn t2_ipv4_fragment_reassembly_delivers_udp_in_netstack() {
    let mut net = TestNet::new_default();
    let u4 = net.stack.udp_socket(AF_INET).unwrap();
    net.stack
        .udp_bind(u4, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 7777))
        .unwrap();

    let local_v4 = net.local_v4();
    let full = build_ip_udp_vec(
        &TEST_PEER_IPV4,
        &local_v4,
        41234,
        7777,
        0x4242,
        64,
        b"0123456789ABCDEF-fragmented-udp!",
        ChecksumMode::Software,
    );
    let l4 = &full[20..]; // 8 + 32 = 40 bytes (split into 24B + 16B fragments!)
    let mut frag1 = vec![0u8; 20 + 24];
    write_ipv4_header(
        &mut frag1,
        &TEST_PEER_IPV4,
        &local_v4,
        IP_PROTO_UDP,
        44,
        0x4242,
        false,
        64,
        0,
        ChecksumMode::Software,
    );
    frag1[6..8].copy_from_slice(&IPV4_FLAG_MF.to_be_bytes());
    frag1[10..12].copy_from_slice(&[0, 0]);
    let c1 = rvisor_kernel_net::wire::ipv4_header_checksum(&frag1[..20]);
    frag1[10..12].copy_from_slice(&c1.to_be_bytes());
    frag1[20..].copy_from_slice(&l4[..24]);

    let mut frag2 = vec![0u8; 20 + 16];
    write_ipv4_header(
        &mut frag2,
        &TEST_PEER_IPV4,
        &local_v4,
        IP_PROTO_UDP,
        36,
        0x4242,
        false,
        64,
        0,
        ChecksumMode::Software,
    );
    frag2[6..8].copy_from_slice(&3u16.to_be_bytes()); // offset 24 = 3 * 8
    frag2[10..12].copy_from_slice(&[0, 0]);
    let c2 = rvisor_kernel_net::wire::ipv4_header_checksum(&frag2[..20]);
    frag2[10..12].copy_from_slice(&c2.to_be_bytes());
    frag2[20..].copy_from_slice(&l4[24..]);

    // Deliver out of order: frag2 then frag1!
    net.inject_raw(&frag2);
    assert_eq!(
        net.stack
            .udp_recvfrom(u4, &mut [0u8; 64], MsgFlags::EMPTY)
            .unwrap_err(),
        Errno::EAGAIN
    );
    net.inject_raw(&frag1);
    let mut out = [0u8; 64];
    let (n, _, _) = net
        .stack
        .udp_recvfrom(u4, &mut out, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(&out[..n], b"0123456789ABCDEF-fragmented-udp!");
}

// ============================================================================
// 2. Egress Port-Block NAT (TCP, UDP, ICMP, Quoted Errors, Multi-Region, Bypass)
// ============================================================================

#[test]
fn t2_t10_egress_port_block_nat_full_lifecycle_multi_region_and_dedicated_bypass() {
    // 1. Exact PlacementRecord::egress_block u64 layout compatibility!
    let pub_r1 = Ipv4Addr::new(198, 51, 100, 10);
    let blk_r1 = EgressPortBlock {
        region_id: 1,
        public_ipv4: pub_r1,
        block_index: 5,
        port_base: 1024 + 5 * 64,
        port_len: 64,
        active_for_new_flows: true,
    };
    let packed = blk_r1.to_placement_u64();
    let expected_packed =
        ((u32::from_be_bytes(pub_r1.octets()) as u64) << 32) | (5u64 << 16) | 64u64;
    assert_eq!(packed, expected_packed);
    assert_eq!(EgressPortBlock::from_placement_u64(packed, 1, 1024), blk_r1);

    let mut net = TestNet::new_default();
    net.stack.add_egress_block(blk_r1);
    let ded_ip = Ipv4Addr::new(203, 0, 113, 55);
    net.stack.add_dedicated_ingress_ip(IpAddr::V4(ded_ip));

    // 2. Outbound TCP connection translates 100.64.0.2:ephemeral -> 198.51.100.10:[port_base..+64)!
    let tcp1 = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_connect(tcp1, SocketAddr::new(TEST_PEER_IPV4, 443), net.now_us)
        .unwrap();
    let (_, syn1) = net.pop_tx_tcp().expect("NATted SYN");
    assert_eq!(syn1.src_ip, IpAddrBytes::from_v4(pub_r1));
    assert!(blk_r1.contains(pub_r1, syn1.src_port));

    // Peer replies to public IP + mapped port -> reverse-translated to 100.64.0.2!
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &IpAddrBytes::from_v4(pub_r1),
        443,
        syn1.src_port,
        0x9000,
        syn1.seq.wrapping_add(1),
        TCP_SYN | TCP_ACK,
        32768,
        &TcpOptions {
            mss: Some(1460),
            ..Default::default()
        },
        &[],
    );
    let (_, ack1) = net.pop_tx_tcp().expect("NATted handshake ACK");
    assert_eq!(ack1.src_ip, IpAddrBytes::from_v4(pub_r1));
    assert_eq!(ack1.src_port, syn1.src_port);
    assert_eq!(net.stack.tcp_state(tcp1), Some(TcpState::Established));

    // 3. UDP & ICMP Echo also translate cleanly through Region 1 block!
    let udp = net.stack.udp_socket(AF_INET).unwrap();
    net.stack
        .udp_sendto(
            udp,
            b"dns-query",
            Some(SocketAddr::new(TEST_PEER_IPV4, 53)),
            net.now_us,
        )
        .unwrap();
    let udp_tx = net.pop_tx().expect("NATted UDP");
    let p_udp = parse_ip_udp(&udp_tx.bytes, ChecksumMode::Software).expect("valid NATted UDP csum");
    assert_eq!(p_udp.src_ip, IpAddrBytes::from_v4(pub_r1));
    assert!(blk_r1.contains(pub_r1, p_udp.src_port));

    let udp_reply = build_ip_udp_vec(
        &TEST_PEER_IPV4,
        &IpAddrBytes::from_v4(pub_r1),
        53,
        p_udp.src_port,
        10,
        64,
        b"dns-answer",
        ChecksumMode::Software,
    );
    net.inject_raw(&udp_reply);
    let mut ubuf = [0u8; 32];
    let (un, _, _) = net
        .stack
        .udp_recvfrom(udp, &mut ubuf, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(&ubuf[..un], b"dns-answer");

    let ping = net.stack.icmp_socket(AF_INET).unwrap();
    net.stack
        .icmp_bind(ping, IpAddrBytes::from_v4(DEFAULT_LOCAL_IPV4), 0x1111)
        .unwrap();
    net.stack
        .icmp_send_echo(ping, TEST_PEER_IPV4, 1, b"nat-ping", net.now_us)
        .unwrap();
    let ping_tx = net.pop_tx().expect("NATted ICMP echo");
    let p_ping =
        parse_ip_icmp(&ping_tx.bytes, ChecksumMode::Software).expect("valid NATted ICMP csum");
    assert_eq!(p_ping.src_ip, IpAddrBytes::from_v4(pub_r1));
    assert!(blk_r1.contains(pub_r1, p_ping.echo_id()));

    let ping_rep = build_icmp_echo_vec(
        &TEST_PEER_IPV4,
        &IpAddrBytes::from_v4(pub_r1),
        true,
        p_ping.echo_id(),
        1,
        11,
        64,
        b"nat-ping",
        ChecksumMode::Software,
    );
    net.inject_raw(&ping_rep);
    let got_ping = net.stack.icmp_recv_echo(ping).unwrap();
    assert_eq!(got_ping.echo_id, 0x1111);
    assert_eq!(got_ping.payload, b"nat-ping");

    // 4. Live cross-region move! Activate Region 2 egress block while Region 1 flow stays live!
    let pub_r2 = Ipv4Addr::new(198, 51, 100, 20);
    let blk_r2 = EgressPortBlock::new(2, pub_r2, 8192, 64);
    net.stack.activate_new_region_egress_block(blk_r2);

    // Existing tcp1 MUST keep using Region 1 public IP & mapped port!
    net.stack
        .tcp_send(tcp1, b"r1-still-alive", net.now_us)
        .unwrap();
    let (r1_raw, r1_data) = net
        .pop_tx_tcp()
        .expect("Region 1 flow continues on old block");
    assert_eq!(r1_data.src_ip, IpAddrBytes::from_v4(pub_r1));
    assert_eq!(r1_data.src_port, syn1.src_port);

    // Inbound ICMP Frag Needed quoting r1_raw reverses through NAT and shrinks tcp1 PMTU!
    let router = IpAddrBytes::v4(203, 0, 113, 1);
    let ptb = build_icmp_ptb_vec(
        &router,
        &IpAddrBytes::from_v4(pub_r1),
        1100,
        &r1_raw,
        ChecksumMode::Software,
    );
    net.inject_raw(&ptb);
    assert_eq!(net.stack.tcp_engine().warm_row(tcp1).unwrap().pmtu, 1100);
    let _ = net.drain_all_tx();

    // New tcp2 allocates from Region 2 block!
    let tcp2 = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_connect(tcp2, SocketAddr::new(TEST_PEER_IPV4, 8443), net.now_us)
        .unwrap();
    let (_, syn2) = net.pop_tx_tcp().expect("Region 2 flow uses new block");
    assert_eq!(syn2.src_ip, IpAddrBytes::from_v4(pub_r2));
    assert!(blk_r2.contains(pub_r2, syn2.src_port));

    // 5. Binary NAT snapshot round-trip preserves BOTH blocks and ALL mappings!
    let nat_snap = net.stack.nat_table().lock().unwrap().snapshot();
    let encoded = nat_snap.encode();
    let decoded = NatTableSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded, nat_snap);
    let restored_nat = NatTable::restore(&decoded).unwrap();
    assert_eq!(restored_nat.blocks().len(), 2);
    assert_eq!(restored_nat.active_mapping_count(), 4);

    // 6. Dedicated-ingress bypasses NAT on BOTH inbound SYN and outbound SYN-ACK reply!
    let srv = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 8080))
        .unwrap();
    net.stack.tcp_listen(srv, 8).unwrap();

    let ded_syn = build_ip_tcp_vec(
        &TcpTxParams {
            src_ip: &TEST_PEER_IPV4,
            dst_ip: &IpAddrBytes::from_v4(ded_ip),
            src_port: 55000,
            dst_port: 8080,
            seq: 100,
            ack: 0,
            flags: TCP_SYN,
            window: 32768,
            ipv4_id: 1,
            ttl: 64,
            dscp_ecn: 0,
            options: &TcpOptions::default(),
            csum: ChecksumMode::Software,
        },
        &[],
    );
    let ded_meta = NicFrameMeta::new(NIC_FLAG_DEDICATED_INGRESS, 0, ded_syn.len() as u32);
    net.inject_with_meta(ded_meta, &ded_syn);
    let sa_frame = net.pop_tx().expect("dedicated ingress reply");
    assert!(sa_frame.meta.has_flag(NIC_FLAG_DEDICATED_INGRESS));
    let sa_parsed = parse_ip_tcp(&sa_frame.bytes, ChecksumMode::Software).unwrap();
    assert_eq!(
        sa_parsed.src_ip,
        IpAddrBytes::from_v4(ded_ip),
        "dedicated ingress reply must NOT be NATted onto egress block"
    );
    assert_eq!(sa_parsed.src_port, 8080);

    // Verify NatOutcome::Bypassed directly on dedicated IP as well.
    let mut nat = NatTable::default();
    nat.add_egress_block(blk_r1);
    nat.add_dedicated_ingress_ip(IpAddr::V4(ded_ip));
    let mut m = NicFrameMeta::new(0, 0, sa_frame.bytes.len() as u32);
    let mut b = sa_frame.bytes.clone();
    assert_eq!(
        nat.translate_outbound(&mut b, &mut m, 1000),
        NatOutcome::Bypassed
    );
}

// ============================================================================
// 3. In-Stack Split-Segment SNI & HTTP Host Domain Guardrail
// ============================================================================

#[test]
fn t2_t10_in_stack_split_segment_sni_and_http_host_guardrail() {
    let policy = DomainPolicy::allowlist_only(&["*.allowed.dev", "pkg.ubuntu.com"]);

    // 1. 1-byte split PQ TLS ClientHello to allowed domain succeeds!
    let mut net = TestNet::new_default();
    net.stack.set_domain_policy(policy.clone());
    let (s_ok, _) = net.create_active_established_v4(443, 0x1000, TcpOptions::default());
    let pq_ok = build_test_tls_client_hello("api.allowed.dev", 1800);
    for chunk in pq_ok.chunks(1) {
        net.stack.tcp_send(s_ok, chunk, net.now_us).unwrap();
    }
    assert_eq!(net.stack.tcp_state(s_ok), Some(TcpState::Established));

    // 2. 1-byte split TLS ClientHello to disallowed domain is rejected with EACCES!
    let mut net2 = TestNet::new_default();
    net2.stack.set_domain_policy(policy.clone());
    let (s_bad, _) = net2.create_active_established_v4(443, 0x2000, TcpOptions::default());
    let pq_bad = build_test_tls_client_hello("exfil.evil.test", 1200);
    let mut denied = false;
    for chunk in pq_bad.chunks(1) {
        match net2.stack.tcp_send(s_bad, chunk, net2.now_us) {
            Ok(_) => {}
            Err(e) => {
                assert_eq!(e, Errno::EACCES);
                denied = true;
                break;
            }
        }
    }
    assert!(
        denied,
        "disallowed SNI split 1-byte-at-a-time must be blocked"
    );

    // 3. 1-byte split HTTP Host header allowed vs denied!
    let mut net3 = TestNet::new_default();
    net3.stack.set_domain_policy(policy.clone());
    let (h_ok, _) = net3.create_active_established_v4(80, 0x3000, TcpOptions::default());
    for chunk in b"GET /dists/noble HTTP/1.1\r\nHost: pkg.ubuntu.com\r\n\r\n".chunks(1) {
        net3.stack.tcp_send(h_ok, chunk, net3.now_us).unwrap();
    }
    assert_eq!(net3.stack.tcp_state(h_ok), Some(TcpState::Established));

    let mut net4 = TestNet::new_default();
    net4.stack.set_domain_policy(policy);
    let (h_bad, _) = net4.create_active_established_v4(80, 0x4000, TcpOptions::default());
    let mut http_denied = false;
    for chunk in b"GET /secret HTTP/1.1\r\nHost: bad.actor:80\r\n\r\n".chunks(1) {
        if let Err(e) = net4.stack.tcp_send(h_bad, chunk, net4.now_us) {
            assert_eq!(e, Errno::EACCES);
            http_denied = true;
            break;
        }
    }
    assert!(
        http_denied,
        "disallowed HTTP Host split 1-byte-at-a-time must be blocked"
    );
}

// ============================================================================
// 4. T8 Durable vs Transient Snapshots & `rx_consumer_idx` Zero Double-Delivery
// ============================================================================

#[test]
fn t8_durable_vs_transient_snapshot_and_rx_consumer_idx_boundary() {
    let mut net = TestNet::new_default();
    net.stack.add_egress_block(EgressPortBlock::new(
        1,
        Ipv4Addr::new(198, 51, 100, 30),
        2048,
        64,
    ));

    let (sock, peer) = net.create_active_established_v4(
        443,
        0x50_0000,
        TcpOptions {
            mss: Some(1460),
            sack_permitted: true,
            timestamp: Some((500, 0)),
            ..Default::default()
        },
    );
    // Notice create_active_established_v4 injected 1 SYN-ACK -> rx_consumer_idx == 1.
    // Inject a batch of 3 data segments in one process_rx_batch!
    let mut batch_pkts = Vec::new();
    for i in 0..3u32 {
        let p = build_ip_tcp_vec(
            &TcpTxParams {
                src_ip: &peer.peer_ip,
                dst_ip: &IpAddrBytes::from_v4(Ipv4Addr::new(198, 51, 100, 30)),
                src_port: peer.peer_port,
                dst_port: net.stack.nat_table().lock().unwrap().blocks()[0].port_base,
                seq: peer.peer_seq.wrapping_add(i * 10),
                ack: peer.peer_ack,
                flags: TCP_ACK,
                window: 32768,
                ipv4_id: (i + 1) as u16,
                ttl: 64,
                dscp_ecn: 0,
                options: &TcpOptions::default(),
                csum: ChecksumMode::Software,
            },
            &[b'A' + (i as u8); 10],
        );
        batch_pkts.push(p);
    }
    let refs: Vec<(NicFrameMeta, &[u8])> = batch_pkts
        .iter()
        .map(|b| (NicFrameMeta::new(0, 0, b.len() as u32), b.as_slice()))
        .collect();
    let idx_before = net.stack.rx_consumer_idx();
    let (processed, _) = net.stack.process_rx_batch(&refs, net.now_us);
    assert_eq!(processed, 3);
    let idx_after = net.stack.rx_consumer_idx();
    assert_eq!(idx_after, idx_before + 3);

    // Compare Transient vs Durable snapshot metadata.
    let snap_t = net.stack.snapshot_transient();
    assert_eq!(snap_t.mode, SnapshotMode::Transient);
    assert!(!snap_t.transient_secrets_stripped);
    assert_eq!(snap_t.rx_consumer_idx, idx_after);

    let snap_d = net.stack.snapshot_durable();
    assert_eq!(snap_d.mode, SnapshotMode::Durable);
    assert!(snap_d.transient_secrets_stripped);
    assert_eq!(snap_d.rx_consumer_idx, idx_after);

    // Restore from transient snapshot -> exact consumer cursor prevents double-delivery!
    let restored = NetStack::restore_snapshot(&snap_t, net.stack.config()).unwrap();
    assert_eq!(restored.rx_consumer_idx(), idx_after);
    assert_eq!(
        restored.nat_table().lock().unwrap().active_mapping_count(),
        1
    );
    let mut buf = [0u8; 64];
    let (n, _) = restored
        .tcp_recv(sock, &mut buf, false, net.now_us)
        .unwrap();
    assert_eq!(n, 30);
    assert_eq!(&buf[..30], b"AAAAAAAAAABBBBBBBBBBCCCCCCCCCC");
}

// ============================================================================
// 5. Hazard B:F5.4 Clone Eager Reset Preserving Listeners + Epoll Wake
// ============================================================================

#[test]
fn t8_hazard_b_f5_4_clone_resets_active_tcp_preserves_listeners_and_wakes_epoll() {
    let mut net = TestNet::new_default();
    let orig_identity = net.stack.identity();
    let pre_clone_epoch = net.stack.sandbox_epoch();

    // 1. Listening TCP socket (MUST survive clone!).
    let listener = net.stack.tcp_socket(AF_INET6).unwrap();
    net.stack
        .tcp_bind(listener, SocketAddr::new(IpAddrBytes::UNSPEC_V6, 8080))
        .unwrap();
    net.stack.tcp_listen(listener, 16).unwrap();

    // 2. Established TCP connection (MUST be eagerly reset with ECONNRESET + wake!).
    let (est_sock, _) = net.create_active_established_v4(443, 0x1000, TcpOptions::default());
    // 3. Connecting SYN_SENT TCP socket (MUST be eagerly reset!).
    let conn_sock = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_connect(conn_sock, SocketAddr::new(TEST_PEER_IPV4, 444), net.now_us)
        .unwrap();
    let _ = net.drain_all_tx();
    // 4. CLOSE_WAIT TCP connection (MUST be eagerly reset!).
    let (cw_sock, cw_peer) = net.create_active_established_v4(445, 0x2000, TcpOptions::default());
    net.inject_tcp(
        &cw_peer.peer_ip,
        &cw_peer.local_ip,
        cw_peer.peer_port,
        cw_peer.local_port,
        cw_peer.peer_seq,
        cw_peer.peer_ack,
        TCP_FIN | TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(cw_sock), Some(TcpState::CloseWait));

    // 5. Bound UDP & ICMP sockets (MUST survive clone!).
    let udp = net.stack.udp_socket(AF_INET).unwrap();
    net.stack
        .udp_bind(udp, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 5300))
        .unwrap();
    let icmp = net.stack.icmp_socket(AF_INET).unwrap();
    net.stack.icmp_bind(icmp, net.local_v4(), 0x3333).unwrap();

    // 6. Configured domain guardrail policy MUST survive snapshot/restore and clone!
    net.stack
        .set_domain_policy(DomainPolicy::allowlist_only(&["api.allowed.test"]));

    // Snapshot template & clone into new sandbox ID!
    let snap = net.stack.snapshot_durable();
    let clone = NetStack::restore_snapshot(&snap, net.stack.config()).unwrap();
    let new_id = JobId::new(2, 999);
    let (reset_count, clone_wakes) = clone.on_clone(new_id);
    assert!(clone.guardrail().lock().unwrap().is_enabled());
    assert!(
        clone
            .guardrail()
            .lock()
            .unwrap()
            .policy()
            .evaluate_host("api.allowed.test")
    );
    assert!(
        !clone
            .guardrail()
            .lock()
            .unwrap()
            .policy()
            .evaluate_host("evil.denied.test")
    );

    // Identity renumbered: new IPv6 & MAC, same local IPv4, bumped sandbox_epoch!
    let new_identity = clone.identity();
    assert_eq!(new_identity.job_id, new_id);
    assert_ne!(new_identity.ipv6_addr, orig_identity.ipv6_addr);
    assert_ne!(new_identity.mac, orig_identity.mac);
    assert_eq!(new_identity.local_ipv4, DEFAULT_LOCAL_IPV4);
    assert!(clone.epoll_needs_rescan(pre_clone_epoch));
    assert!(clone.sandbox_epoch() > pre_clone_epoch);

    // All 3 inherited active/connecting/closing TCP connections reset & epoll waiters woken!
    assert_eq!(reset_count, 3);
    for sock in [est_sock, conn_sock, cw_sock] {
        assert_eq!(clone.tcp_state(sock), Some(TcpState::Closed));
        assert!(
            clone
                .tcp_poll_readiness(sock)
                .contains(Readiness::ERR | Readiness::HUP)
        );
        assert!(
            clone_wakes.wakes.iter().any(|w| {
                w.token == sock.wait_token()
                    && w.readiness.contains(Readiness::ERR | Readiness::HUP)
            }),
            "clone must emit deferred EPOLLERR|EPOLLHUP wake for reset connection"
        );
        let mut buf = [0u8; 16];
        assert_eq!(
            clone
                .tcp_recv(sock, &mut buf, false, net.now_us)
                .unwrap_err(),
            net_errno::ECONNRESET
        );
    }

    // Listener, UDP, and ICMP sockets survived clone intact!
    assert_eq!(clone.tcp_state(listener), Some(TcpState::Listen));
    assert!(clone.udp_poll_readiness(udp).contains(Readiness::OUT));
    let mut clone_net = TestNet {
        stack: clone,
        now_us: net.now_us,
        tx_frames: std::collections::VecDeque::new(),
        wakes: rvisor_kernel_net::abi::DeferredActions::new(),
    };
    let clone_v6 = clone_net.local_v6();
    let peer_v6 = IpAddrBytes::v6([0xfd, 0, 0x72, 0x76, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x42]);
    clone_net.inject_tcp(
        &peer_v6,
        &clone_v6,
        60000,
        8080,
        500,
        0,
        TCP_SYN,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, sa) = clone_net
        .pop_tx_tcp()
        .expect("cloned listener must accept new connections on renumbered IPv6");
    assert_eq!(sa.src_ip, clone_v6);
    assert_eq!(sa.flags & (TCP_SYN | TCP_ACK), TCP_SYN | TCP_ACK);
}

// ============================================================================
// 6. M8 Chained Schema Upgrades (`V1 -> V2 -> V3`) & Pre-Activation Rollback
// ============================================================================

#[test]
fn t8_m8_chained_schema_upgrades_canary_rollback_and_offline_migration() {
    let mut net = TestNet::new_default();
    let (sock, mut peer) = net.create_active_established_v4(
        8080,
        0x70_0000,
        TcpOptions {
            mss: Some(1460),
            timestamp: Some((1000, 0)),
            ..Default::default()
        },
    );
    assert_eq!(net.stack.schema_version(), (NetSchemaVersion::V1, false));

    // Capture a V1 snapshot before upgrading to test offline snapshot upgrade later!
    let v1_snap = net.stack.snapshot_durable();

    // Step 1: O(1) additive zero-default V1 -> V2 (ECN telemetry column).
    net.stack.upgrade_v1_to_v2().unwrap();
    assert_eq!(net.stack.schema_version(), (NetSchemaVersion::V2, false));
    let conn_h = net.stack.tcp_engine().resolve_conn(sock).unwrap();
    {
        let shard = net.stack.tcp_engine().lock_shard(conn_h.shard as usize);
        let ecn = shard.read_v2_ecn(conn_h).expect("V2 ECN column present");
        assert_eq!(ecn.ecn_ce_marks, 0);
        assert_eq!(ecn.dsack_dups, 0);
    }

    // Step 2: Add-then-switch V2 -> V3 (64-bit ns RTT column populated from V2 us RTTs).
    let migrated = net.stack.upgrade_v2_to_v3().unwrap();
    assert_eq!(migrated, 1);
    assert_eq!(net.stack.schema_version(), (NetSchemaVersion::V3, false));
    let srtt_us_before = net.stack.tcp_engine().hot_row(sock).unwrap().srtt_us;
    {
        let shard = net.stack.tcp_engine().lock_shard(conn_h.shard as usize);
        let rtt_v3 = shard
            .read_v3_rtt_ns(conn_h)
            .expect("V3 ns RTT column present");
        assert_eq!(rtt_v3.srtt_ns, (srtt_us_before as u64) * 1_000);
    }

    // Live traffic flows seamlessly during V3 pre-activation canary (dual-writing V2 & V3)!
    net.stack
        .tcp_send(sock, b"canary-payload", net.now_us)
        .unwrap();
    let (_, data) = net.pop_tx_tcp().expect("live TX during V3 canary");
    assert_eq!(data.payload, b"canary-payload");
    net.advance_ms(40);
    peer.peer_ack = peer.peer_ack.wrapping_add(14);
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions {
            timestamp: Some((1050, data.options.timestamp.unwrap().0)),
            ..Default::default()
        },
        &[],
    );

    // Step 3: Canary rollback V3 -> V2 BEFORE activation succeeds with ZERO connection state loss!
    net.stack.rollback_v3_to_v2().unwrap();
    assert_eq!(net.stack.schema_version(), (NetSchemaVersion::V2, false));
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));
    net.stack
        .tcp_send(sock, b"post-rollback", net.now_us)
        .unwrap();
    let (_, data2) = net.pop_tx_tcp().expect("TX continues after rollback");
    assert_eq!(data2.seq, peer.peer_ack);
    assert_eq!(data2.payload, b"post-rollback");

    // Step 4: Re-upgrade V2 -> V3 and ACTIVATE; rollback after activation MUST be rejected!
    net.stack.upgrade_v2_to_v3().unwrap();
    net.stack.activate_v3().unwrap();
    assert_eq!(net.stack.schema_version(), (NetSchemaVersion::V3, true));
    assert_eq!(net.stack.rollback_v3_to_v2().unwrap_err(), Errno::EINVAL);

    // Step 5: Offline snapshot upgrade V1 -> V3 & restore!
    let mut upgraded_snap = v1_snap;
    upgraded_snap.upgrade_to_latest().unwrap();
    assert_eq!(upgraded_snap.schema_version, NetSchemaVersion::V3);
    assert!(upgraded_snap.v3_activated);
    let restored_v3 = NetStack::restore_snapshot(&upgraded_snap, net.stack.config()).unwrap();
    assert_eq!(restored_v3.schema_version(), (NetSchemaVersion::V3, true));
    assert_eq!(restored_v3.tcp_state(sock), Some(TcpState::Established));
}

// ============================================================================
// 7. `/proc/net/*` & `/proc/sys/net/*` Formatters & Tunables
// ============================================================================

#[test]
fn t2_proc_net_and_sysctl_formatters() {
    let mut net = TestNet::new_default();
    let l4 = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(l4, SocketAddr::v4(0, 0, 0, 0, 8080))
        .unwrap();
    net.stack.tcp_listen(l4, 16).unwrap();

    let (est4, _) = net.create_active_established_v4(443, 0x1000, TcpOptions::default());
    let (est6, _) = net.create_active_established_v6(8443, 0x2000, TcpOptions::default());
    let u4 = net.stack.udp_socket(AF_INET).unwrap();
    net.stack
        .udp_bind(u4, SocketAddr::v4(0, 0, 0, 0, 5353))
        .unwrap();
    let u6 = net.stack.udp_socket(AF_INET6).unwrap();
    net.stack
        .udp_bind(u6, SocketAddr::new(IpAddrBytes::UNSPEC_V6, 5354))
        .unwrap();

    let proc_tcp = net.stack.proc_net_tcp();
    assert!(proc_tcp.contains(":1F90 ")); // 8080 == 0x1F90 (LISTEN = 0A)
    assert!(proc_tcp.contains(" 0A "));
    assert!(proc_tcp.contains(":01BB 01 ")); // 443 == 0x01BB (ESTABLISHED = 01)

    let proc_tcp6 = net.stack.proc_net_tcp6();
    assert!(proc_tcp6.contains(":20FB 01 ")); // 8443 == 0x20FB

    let proc_udp = net.stack.proc_net_udp();
    assert!(proc_udp.contains(":14E9 ")); // 5353 == 0x14E9
    let proc_udp6 = net.stack.proc_net_udp6();
    assert!(proc_udp6.contains(":14EA ")); // 5354 == 0x14EA

    let proc_dev = net.stack.proc_net_dev();
    assert!(proc_dev.contains("lo:"));
    assert!(proc_dev.contains("eth0:"));

    let proc_route = net.stack.proc_net_route();
    assert!(proc_route.contains("eth0\t00000000"));

    // Sysctl get/set roundtrip + validation!
    assert_eq!(
        net.stack
            .get_sysctl("/proc/sys/net/ipv4/tcp_congestion_control")
            .as_deref(),
        Some("cubic\n")
    );
    net.stack
        .set_sysctl("net.ipv4.tcp_congestion_control", "reno")
        .unwrap();
    assert_eq!(
        net.stack
            .get_sysctl("net/ipv4/tcp_congestion_control")
            .as_deref(),
        Some("reno\n")
    );
    net.stack
        .set_sysctl("net/ipv4/ip_local_port_range", "20000 30000")
        .unwrap();
    assert_eq!(
        net.stack
            .get_sysctl("net/ipv4/ip_local_port_range")
            .as_deref(),
        Some("20000\t30000\n")
    );
    net.stack.set_sysctl("net/core/somaxconn", "8192").unwrap();
    assert_eq!(
        net.stack.get_sysctl("net/core/somaxconn").as_deref(),
        Some("8192\n")
    );
    assert_eq!(
        net.stack
            .set_sysctl("net/ipv4/tcp_rmem", "1024 4096 8192")
            .unwrap_err(),
        Errno::EINVAL
    );
    let _ = (est4, est6);
}

// ============================================================================
// 8. Multi-Core Flow-Hash-Sharded Concurrency Stress (No Cross-Shard Deadlocks)
// ============================================================================

#[test]
fn t2_multicore_sharded_dataplane_stress_no_deadlocks() {
    let cfg = TcpConfig {
        checksum: ChecksumMode::Offloaded,
        enable_delayed_ack: false,
        ..TcpConfig::default()
    };
    let engine = Arc::new(TcpEngine::new(16, 64, cfg));

    let local_ip = IpAddrBytes::v4(10, 0, 0, 1);
    let remote_ip = IpAddrBytes::v4(10, 0, 0, 2);

    // Pre-establish 64 flows spread across all 16 shards!
    let mut flows = Vec::new();
    for i in 0..64u16 {
        let lp = 20000 + i;
        let rp = 30000 + i;
        let h = engine.insert_established(local_ip, lp, remote_ip, rp, 1000, 5000, 1_000_000);
        flows.push((h, lp, rp));
    }

    let mut handles = Vec::new();
    for t in 0..8usize {
        let eng = Arc::clone(&engine);
        let my_flows: Vec<_> = flows[t * 8..(t + 1) * 8].to_vec();
        handles.push(thread::spawn(move || {
            let mut sink = SlabTxSink::with_capacity(256 * 1024, 256);
            let mut actions = rvisor_kernel_net::abi::DeferredActions::new();
            let payload = [0x5Au8; 1024];
            let mut rbuf = [0u8; 1024];

            for round in 0..50u32 {
                let now_us = 1_000_000 + (round as u64) * 1000;
                for &(h, lp, rp) in &my_flows {
                    sink.reset();
                    let seq = 5000u32.wrapping_add(round * 1024);
                    let seg = rvisor_kernel_net::wire::tcp::ParsedTcpSegment {
                        src_ip: remote_ip,
                        dst_ip: local_ip,
                        src_port: rp,
                        dst_port: lp,
                        seq,
                        ack: 1000,
                        flags: TCP_ACK | TCP_PSH,
                        window: 65535,
                        urgent_ptr: 0,
                        ttl: 64,
                        ipv4_id: 1,
                        dscp_ecn: 0,
                        options: TcpOptions::default(),
                        payload: &payload,
                    };
                    eng.on_tcp_segment(&seg, false, now_us, &mut sink, &mut actions, false);
                    let n = eng
                        .recv(
                            rvisor_kernel_net::tcp::TcpSocketId::Conn(h),
                            &mut rbuf,
                            false,
                            now_us,
                            &mut sink,
                        )
                        .unwrap();
                    assert_eq!(n, 1024);
                }
            }
        }));
    }

    for jh in handles {
        jh.join().expect("worker thread must complete cleanly");
    }
    assert_eq!(engine.total_live_connections(), 64);
    let _ = SandboxEpoch(1);
    let _ = SandboxNetworkIdentity::new_default(JobId::new(1, 1));
}

#[test]
fn guardrail_buffers_pending_bytes_without_pre_verdict_wire_leak() {
    let policy = DomainPolicy::allowlist_only(&["api.allowed.dev"]);
    let mut net = TestNet::new_default();
    net.stack.set_domain_policy(policy);
    let (sock, _) = net.create_active_established_v4(443, 0x1000, TcpOptions::default());
    // Drain handshake frames.
    let _ = net.drain_all_tx();

    let hello_bad = build_test_tls_client_hello("evil.exfil.test", 512);
    let mut denied = false;
    for chunk in hello_bad.chunks(1) {
        match net.stack.tcp_send(sock, chunk, net.now_us) {
            Ok((n, _)) => {
                assert_eq!(n, 1);
                // While verdict is Pending, ZERO payload frames may be transmitted!
                let frames = net.drain_all_tx();
                for f in &frames {
                    let seg = parse_ip_tcp(&f.bytes, ChecksumMode::Software).unwrap();
                    assert!(
                        seg.payload.is_empty(),
                        "pre-verdict TCP payload leaked onto wire while Pending!"
                    );
                }
            }
            Err(e) => {
                assert_eq!(e, Errno::EACCES);
                denied = true;
                break;
            }
        }
    }
    assert!(denied, "disallowed split ClientHello must return EACCES");

    // Even after EACCES/close, ZERO payload bytes of the denied request may appear on wire.
    let after = net.drain_all_tx();
    for f in &after {
        let seg = parse_ip_tcp(&f.bytes, ChecksumMode::Software).unwrap();
        assert!(
            seg.payload.is_empty(),
            "denied payload leaked onto wire during close!"
        );
    }
    assert_eq!(
        net.stack.guardrail().lock().unwrap().flow_count(),
        0,
        "denied flow must be removed from guardrail immediately"
    );
}

#[test]
fn guardrail_flushes_allowed_prefix_in_order_across_partial_writes_and_eagain() {
    let policy = DomainPolicy::allowlist_only(&["api.allowed.dev"]);
    let mut net = TestNet::new_default();
    net.stack.set_domain_policy(policy);
    let (sock, mut peer) = net.create_active_established_v4(443, 0x2000, TcpOptions::default());
    let _ = net.drain_all_tx();

    // Shrink SO_SNDBUF to 4096 bytes so flushing a buffered prefix + trailing data hits EAGAIN.
    let sndbuf: i32 = 4096;
    net.stack
        .tcp_setsockopt(
            sock,
            rvisor_kernel_net::abi::SOL_SOCKET,
            7, /* SO_SNDBUF */
            &sndbuf.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();

    // Build an allowed PQ ClientHello (~2600 bytes) plus 6000 bytes of follow-up application data.
    let mut full_stream = build_test_tls_client_hello("api.allowed.dev", 2500);
    let tail: Vec<u8> = (0..6000).map(|i| (i % 251) as u8).collect();
    full_stream.extend_from_slice(&tail);

    let mut received = Vec::new();
    let collect_and_ack = |net: &mut TestNet,
                           peer: &mut rvisor_kernel_net::stack::PeerConnState,
                           rx: &mut Vec<u8>| {
        let frames = net.drain_all_tx();
        for f in frames {
            let seg = parse_ip_tcp(&f.bytes, ChecksumMode::Software).unwrap();
            if !seg.payload.is_empty() {
                rx.extend_from_slice(seg.payload);
                peer.peer_ack = seg.seq.wrapping_add(seg.payload.len() as u32);
            }
        }
        if !rx.is_empty() {
            let ack_pkt = build_ip_tcp_vec(
                &TcpTxParams {
                    src_ip: &peer.peer_ip,
                    dst_ip: &peer.local_ip,
                    src_port: peer.peer_port,
                    dst_port: peer.local_port,
                    seq: peer.peer_seq,
                    ack: peer.peer_ack,
                    flags: TCP_ACK,
                    window: 65535,
                    ttl: 64,
                    ipv4_id: 100,
                    dscp_ecn: 0,
                    options: &TcpOptions::default(),
                    csum: ChecksumMode::Software,
                },
                &[],
            );
            let meta = NicFrameMeta::new(0, 0, ack_pkt.len() as u32);
            net.stack
                .process_rx_batch(&[(meta, ack_pkt.as_slice())], net.now_us);
        }
    };

    // Send in 1000-byte chunks, retrying on EAGAIN after peer ACKs free SO_SNDBUF.
    let mut offset = 0usize;
    let mut eagain_seen = false;
    while offset < full_stream.len() {
        let end = (offset + 1000).min(full_stream.len());
        match net
            .stack
            .tcp_send(sock, &full_stream[offset..end], net.now_us)
        {
            Ok((n, _)) => {
                assert!(n > 0);
                offset += n;
            }
            Err(Errno::EAGAIN) => {
                eagain_seen = true;
                collect_and_ack(&mut net, &mut peer, &mut received);
            }
            Err(e) => panic!("unexpected tcp_send error: {e:?}"),
        }
    }
    // Drain any remaining buffered bytes / in-flight segments.
    for _ in 0..8 {
        let _ = net.stack.tcp_send(sock, &[], net.now_us);
        collect_and_ack(&mut net, &mut peer, &mut received);
        if received.len() >= full_stream.len() {
            break;
        }
    }

    assert!(
        eagain_seen,
        "test should exercise EAGAIN/partial-write path under small SO_SNDBUF"
    );
    assert_eq!(
        received, full_stream,
        "reconstructed wire stream must match sent bytes exactly with zero duplication or loss"
    );
}

#[test]
fn guardrail_cleans_up_flows_on_deny_close_rst_and_failed_connect() {
    let policy = DomainPolicy::allowlist_only(&["api.allowed.dev"]);
    let mut net = TestNet::new_default();
    net.stack.set_domain_policy(policy);

    // 1. Flow cleaned up on tcp_close.
    let (s1, _) = net.create_active_established_v4(443, 0x3000, TcpOptions::default());
    net.stack
        .tcp_send(s1, &[0x16, 0x03, 0x01], net.now_us)
        .unwrap();
    assert_eq!(net.stack.guardrail().lock().unwrap().flow_count(), 1);
    net.stack.tcp_close(s1, net.now_us).unwrap();
    let _ = net.drain_all_tx();
    assert_eq!(net.stack.guardrail().lock().unwrap().flow_count(), 0);

    // 2. Flow cleaned up on peer TCP_RST.
    let (s2, peer2) = net.create_active_established_v4(443, 0x4000, TcpOptions::default());
    net.stack
        .tcp_send(s2, &[0x16, 0x03, 0x01], net.now_us)
        .unwrap();
    assert_eq!(net.stack.guardrail().lock().unwrap().flow_count(), 1);
    let rst_pkt = build_ip_tcp_vec(
        &TcpTxParams {
            src_ip: &peer2.peer_ip,
            dst_ip: &peer2.local_ip,
            src_port: peer2.peer_port,
            dst_port: peer2.local_port,
            seq: peer2.peer_seq,
            ack: peer2.peer_ack,
            flags: TCP_RST | TCP_ACK,
            window: 0,
            ttl: 64,
            ipv4_id: 200,
            dscp_ecn: 0,
            options: &TcpOptions::default(),
            csum: ChecksumMode::Software,
        },
        &[],
    );
    let meta = NicFrameMeta::new(0, 0, rst_pkt.len() as u32);
    net.stack
        .process_rx_batch(&[(meta, rst_pkt.as_slice())], net.now_us);
    assert_eq!(
        net.stack.guardrail().lock().unwrap().flow_count(),
        0,
        "peer RST must prune flow from guardrail"
    );

    // 3. Flow cleaned up on tcp_disconnect_failed_connect.
    let s3 = net.stack.tcp_socket(AF_INET).unwrap();
    let remote = SocketAddr::new(TEST_PEER_IPV4, 443);
    let (h3, _) = net.stack.tcp_connect(s3, remote, net.now_us).unwrap();
    // Simulate a flow entry registered for h3, then disconnect failed connect.
    net.stack
        .guardrail()
        .lock()
        .unwrap()
        .inspect_outbound_bytes(h3, &[0x16, 0x03]);
    assert_eq!(net.stack.guardrail().lock().unwrap().flow_count(), 1);
    assert_eq!(net.stack.tcp_disconnect_failed_connect(s3), Some(h3));
    assert_eq!(
        net.stack.guardrail().lock().unwrap().flow_count(),
        0,
        "disconnect_failed_connect must remove flow from guardrail"
    );
}

#[test]
fn guardrail_flushes_stranded_pending_tx_on_peer_ack_without_followup_send() {
    let policy = DomainPolicy::allowlist_only(&["api.allowed.dev"]);
    let mut net = TestNet::new_default();
    net.stack.set_domain_policy(policy);
    let (sock, mut peer) = net.create_active_established_v4(443, 0x5000, TcpOptions::default());
    let _ = net.drain_all_tx();

    // Request SO_SNDBUF = 2048 (Linux doubles and clamps to MIN_SO_SNDBUF = 4608 bytes),
    // so flushing a >5 KiB allowed ClientHello hits TCP EAGAIN and leaves the tail in pending_tx.
    let sndbuf: i32 = 2048;
    net.stack
        .tcp_setsockopt(
            sock,
            rvisor_kernel_net::abi::SOL_SOCKET,
            7, /* SO_SNDBUF */
            &sndbuf.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();

    // Build an allowed >5 KiB TLS ClientHello (< 8 KiB guardrail cap, > 4608 B effective SO_SNDBUF).
    let hello = build_test_tls_client_hello("api.allowed.dev", 5000);
    assert!(hello.len() > 5000);

    // Send the entire ClientHello in one write; caller now blocks in recv() with NO follow-up tcp_send.
    let (written, _) = net.stack.tcp_send(sock, &hello, net.now_us).unwrap();
    assert_eq!(
        written,
        hello.len(),
        "guardrail must accept the entire ClientHello into pending_tx"
    );
    assert!(
        net.stack.guardrail().lock().unwrap().has_pending_tx(),
        "partial flush under effective SO_SNDBUF=4608 must leave unsent tail in guardrail.pending_tx"
    );

    // Pump peer ACKs via process_rx_batch ONLY (no follow-up tcp_send calls!).
    let mut received = Vec::new();
    for round in 0..8 {
        let frames = net.drain_all_tx();
        let mut got_new = false;
        for f in frames {
            let seg = parse_ip_tcp(&f.bytes, ChecksumMode::Software).unwrap();
            if !seg.payload.is_empty() {
                assert_eq!(
                    seg.seq, peer.peer_ack,
                    "segments must arrive strictly in order without gaps or duplicates"
                );
                received.extend_from_slice(seg.payload);
                peer.peer_ack = seg.seq.wrapping_add(seg.payload.len() as u32);
                got_new = true;
            }
        }
        if received.len() >= hello.len() {
            break;
        }
        assert!(
            got_new,
            "stalled at {}/{} bytes on round {round} with no further outbound segments",
            received.len(),
            hello.len()
        );
        let ack_pkt = build_ip_tcp_vec(
            &TcpTxParams {
                src_ip: &peer.peer_ip,
                dst_ip: &peer.local_ip,
                src_port: peer.peer_port,
                dst_port: peer.local_port,
                seq: peer.peer_seq,
                ack: peer.peer_ack,
                flags: TCP_ACK,
                window: 65535,
                ttl: 64,
                ipv4_id: 300 + round as u16,
                dscp_ecn: 0,
                options: &TcpOptions::default(),
                csum: ChecksumMode::Software,
            },
            &[],
        );
        let meta = NicFrameMeta::new(0, 0, ack_pkt.len() as u32);
        net.stack
            .process_rx_batch(&[(meta, ack_pkt.as_slice())], net.now_us);
    }

    assert_eq!(
        received, hello,
        "peer must receive the entire >5 KiB ClientHello after ACKs with zero follow-up tcp_send calls"
    );
    assert!(
        !net.stack.guardrail().lock().unwrap().has_pending_tx(),
        "guardrail pending_tx must be completely drained after peer ACKs"
    );
}
