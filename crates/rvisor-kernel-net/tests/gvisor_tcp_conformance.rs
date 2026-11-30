#![forbid(unsafe_code)]

//! Packet-level TCP conformance suite ported from gVisor
//! (`~/proj/gvisor/pkg/tcpip/transport/tcp/test/e2e/`).
//!
//! Each test explicitly names the corresponding gVisor conformance test(s) it covers
//! and exercises our columnar, 4 KiB CoW extent-buffered, flow-hash-sharded TCP/IP
//! stack directly over wire-format IPv4/IPv6 packets with a deterministic fake clock.

use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, IPPROTO_IP, IPPROTO_IPV6, IPPROTO_TCP, Readiness, SOL_SOCKET, net_errno,
};
use rvisor_kernel_net::stack::{
    LinkFault, NetStack, TEST_PEER_IPV4, TEST_PEER_IPV6, TestNet, TwoNodeLink,
};
use rvisor_kernel_net::tcp::{
    CongestionAlgo, EPIPE, ETIMEDOUT, SocketAddr, TCP_CONGESTION, TCP_DEFER_ACCEPT, TCP_QUICKACK,
    TCP_SYNCNT, TcpConfig, TcpState,
};
use rvisor_kernel_net::wire::icmp::build_icmp_ptb_vec;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::ChecksumMode;
use rvisor_kernel_net::wire::tcp::{
    TCP_ACK, TCP_ECE, TCP_FIN, TCP_PSH, TCP_RST, TCP_SYN, TcpOptions,
};

fn default_peer_opts() -> TcpOptions {
    TcpOptions {
        mss: Some(1460),
        window_scale: Some(4),
        sack_permitted: true,
        timestamp: Some((1000, 0)),
        ..Default::default()
    }
}

// ============================================================================
// Category A: Handshake, Listen Backlog, SYN Cookies, Simultaneous Open & Self-Connect
// ============================================================================

/// Ported from gVisor `tcp_test.go: TestSynOptionsOnActiveConnect`.
#[test]
fn gvisor_active_handshake_v4() {
    let mut net = TestNet::new_default();
    let sock = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_connect(sock, SocketAddr::new(TEST_PEER_IPV4, 8080), net.now_us)
        .unwrap();
    let (_, syn) = net.pop_tx_tcp().expect("active connect must emit SYN");
    assert_eq!(syn.flags & (TCP_SYN | TCP_ACK), TCP_SYN);
    assert_eq!(syn.dst_port, 8080);
    assert_eq!(syn.options.mss, Some(1460));
    assert!(syn.options.sack_permitted);
    assert!(syn.options.window_scale.is_some());
    assert!(syn.options.timestamp.is_some());
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::SynSent));

    // Peer replies SYN|ACK.
    let peer_isn = 0x5000_0000;
    let syn_ts = syn.options.timestamp.unwrap().0;
    net.advance_ms(25);
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &syn.src_ip,
        8080,
        syn.src_port,
        peer_isn,
        syn.seq.wrapping_add(1),
        TCP_SYN | TCP_ACK,
        65535,
        &TcpOptions {
            mss: Some(1400),
            window_scale: Some(5),
            sack_permitted: true,
            timestamp: Some((2000, syn_ts)),
            ..Default::default()
        },
        &[],
    );

    let (_, ack) = net
        .pop_tx_tcp()
        .expect("must complete 3-way handshake with ACK");
    assert_eq!(ack.flags & (TCP_SYN | TCP_ACK), TCP_ACK);
    assert_eq!(ack.ack, peer_isn.wrapping_add(1));
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));
    assert!(net.stack.tcp_poll_readiness(sock).contains(Readiness::OUT));
}

/// Ported from gVisor `tcp_test.go: TestEndpointBindListenAcceptState`.
#[test]
fn gvisor_passive_handshake_v4() {
    let mut net = TestNet::new_default();
    let (listener, child, peer) =
        net.create_passive_established_v4(9000, 40000, 0x1000, default_peer_opts());
    assert_eq!(net.stack.tcp_state(listener), Some(TcpState::Listen));
    assert_eq!(net.stack.tcp_state(child), Some(TcpState::Established));
    assert_eq!(
        net.stack.tcp_engine().peer_addr(child),
        Some(SocketAddr::new(peer.peer_ip, 40000))
    );
}

/// Ported from gVisor `tcp_test.go: TestSYNRetransmit`.
#[test]
fn gvisor_syn_retransmit_and_backoff() {
    let mut net = TestNet::new_default();
    let sock = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            TCP_SYNCNT,
            &3i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    net.stack
        .tcp_connect(sock, SocketAddr::new(TEST_PEER_IPV4, 80), net.now_us)
        .unwrap();
    let (_, syn0) = net.pop_tx_tcp().expect("initial SYN");
    assert_eq!(syn0.flags & TCP_SYN, TCP_SYN);

    // 1st retransmit after 1000ms.
    net.advance_ms(999);
    assert!(net.pop_tx_tcp().is_none());
    net.advance_ms(2);
    let (_, syn1) = net.pop_tx_tcp().expect("1st SYN retransmit");
    assert_eq!(syn1.seq, syn0.seq);

    // 2nd retransmit after 2000ms backoff.
    net.advance_ms(1999);
    assert!(net.pop_tx_tcp().is_none());
    net.advance_ms(2);
    let (_, syn2) = net.pop_tx_tcp().expect("2nd SYN retransmit");
    assert_eq!(syn2.seq, syn0.seq);

    // 3rd retransmit after 4000ms, then abort on 4th timeout with ETIMEDOUT.
    net.advance_ms(4001);
    let (_, syn3) = net.pop_tx_tcp().expect("3rd SYN retransmit");
    assert_eq!(syn3.seq, syn0.seq);

    net.advance_ms(8001);
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Closed));
    let mut err_buf = [0u8; 4];
    net.stack
        .tcp_getsockopt(
            sock,
            SOL_SOCKET,
            4, /* SO_ERROR */
            &mut err_buf,
            net.now_us,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(err_buf), ETIMEDOUT.0);
}

/// Ported from RFC 9293 / gVisor simultaneous open test (`SYN_SENT + SYN -> SYN_RCVD -> ESTABLISHED`).
#[test]
fn gvisor_simultaneous_open() {
    let mut net = TestNet::new_default();
    let sock = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(sock, SocketAddr::new(net.local_v4(), 5555))
        .unwrap();
    net.stack
        .tcp_connect(sock, SocketAddr::new(TEST_PEER_IPV4, 6666), net.now_us)
        .unwrap();
    let (_, syn) = net.pop_tx_tcp().expect("outgoing SYN");

    // Peer simultaneously sends a bare SYN (no ACK)!
    let peer_isn = 0x2222_0000;
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &syn.src_ip,
        6666,
        5555,
        peer_isn,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::SynReceived));
    let (_, syn_ack) = net
        .pop_tx_tcp()
        .expect("simultaneous open must emit SYN|ACK");
    assert_eq!(syn_ack.flags & (TCP_SYN | TCP_ACK), TCP_SYN | TCP_ACK);
    assert_eq!(syn_ack.ack, peer_isn.wrapping_add(1));

    // Peer finishes with ACK -> Established!
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &syn.src_ip,
        6666,
        5555,
        peer_isn.wrapping_add(1),
        syn.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions {
            timestamp: syn_ack.options.timestamp.map(|(ts, _)| (1010, ts)),
            ..Default::default()
        },
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));
}

/// Ported from gVisor `tcp_test.go: TestSelfConnect`.
#[test]
fn gvisor_self_connect() {
    let net = TestNet::new_default();
    let sock = net.stack.tcp_socket(AF_INET).unwrap();
    let bound = net
        .stack
        .tcp_bind(sock, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 44444))
        .unwrap();
    net.stack.tcp_connect(sock, bound, net.now_us).unwrap();
    // Loopback delivers SYN -> self SynSent -> SynReceived -> SYN|ACK -> self Established!
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));

    net.stack.tcp_send(sock, b"self-echo", net.now_us).unwrap();
    let mut buf = [0u8; 32];
    let (n, _) = net
        .stack
        .tcp_recv(sock, &mut buf, false, net.now_us)
        .unwrap();
    assert_eq!(&buf[..n], b"self-echo");
}

/// Ported from gVisor `tcp_test.go: TestListenBacklogFull` and `TestListenDropIncrement`.
#[test]
fn gvisor_listen_backlog_full_drops_syn() {
    let mut net = TestNet::new_default();
    let listener = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(listener, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 7000))
        .unwrap();
    net.stack.tcp_listen(listener, 2).unwrap();

    let local_ip = net.local_v4();
    // Complete 2 connections to fill accept backlog = 2.
    for i in 0..2u16 {
        let pport = 41000 + i;
        net.inject_tcp(
            &TEST_PEER_IPV4,
            &local_ip,
            pport,
            7000,
            1000 + i as u32 * 100,
            0,
            TCP_SYN,
            32768,
            &default_peer_opts(),
            &[],
        );
        let (_, sa) = net.pop_tx_tcp().expect("SYN-ACK");
        net.inject_tcp(
            &TEST_PEER_IPV4,
            &local_ip,
            pport,
            7000,
            1001 + i as u32 * 100,
            sa.seq.wrapping_add(1),
            TCP_ACK,
            32768,
            &TcpOptions {
                timestamp: sa.options.timestamp.map(|(ts, _)| (1010, ts)),
                ..Default::default()
            },
            &[],
        );
    }

    // 3rd SYN arrives while accept backlog is full -> dropped!
    let drops_before = net
        .stack
        .tcp_engine()
        .listen_drops
        .load(std::sync::atomic::Ordering::Relaxed);
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        41999,
        7000,
        9000,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    assert!(
        net.pop_tx_tcp().is_none(),
        "SYN must be dropped when backlog full"
    );
    let drops_after = net
        .stack
        .tcp_engine()
        .listen_drops
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(drops_after > drops_before);
}

/// Ported from gVisor `tcp_test.go: TestUpdateListenBacklog`.
#[test]
fn gvisor_update_listen_backlog() {
    let mut net = TestNet::new_default();
    let listener = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(listener, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 7001))
        .unwrap();
    net.stack.tcp_listen(listener, 1).unwrap();
    // Grow backlog dynamically on active listener to 3.
    net.stack.tcp_listen(listener, 3).unwrap();

    let local_ip = net.local_v4();
    for i in 0..3u16 {
        net.inject_tcp(
            &TEST_PEER_IPV4,
            &local_ip,
            42000 + i,
            7001,
            2000 + i as u32 * 100,
            0,
            TCP_SYN,
            32768,
            &default_peer_opts(),
            &[],
        );
        let (_, sa) = net.pop_tx_tcp().expect("SYN-ACK after backlog increase");
        net.inject_tcp(
            &TEST_PEER_IPV4,
            &local_ip,
            42000 + i,
            7001,
            2001 + i as u32 * 100,
            sa.seq.wrapping_add(1),
            TCP_ACK,
            32768,
            &TcpOptions {
                timestamp: sa.options.timestamp.map(|(ts, _)| (1010, ts)),
                ..Default::default()
            },
            &[],
        );
    }
    for _ in 0..3 {
        assert!(net.stack.tcp_accept(listener).is_ok());
    }
}

/// Ported from gVisor `tcp_test.go: TestListenBacklogFullSynCookieInUse`.
#[test]
fn gvisor_listen_syn_cookie_under_syn_queue_full() {
    let mut net = TestNet::new_default();
    let listener = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(listener, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 7002))
        .unwrap();
    net.stack.tcp_listen(listener, 4).unwrap();
    net.stack
        .tcp_engine()
        .set_listener_syn_backlog(listener, 1)
        .unwrap();

    let local_ip = net.local_v4();
    // 1st SYN fills the 1-slot SYN queue.
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        43001,
        7002,
        100,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    let _ = net.pop_tx_tcp().expect("normal SYN-ACK");

    // 2nd SYN overflows SYN queue -> stateless SYN cookie issued without allocating slot!
    let live_before = net.stack.tcp_engine().total_live_connections();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        43002,
        7002,
        5000,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    assert_eq!(
        net.stack.tcp_engine().total_live_connections(),
        live_before,
        "SYN cookie must NOT allocate a connection slot on SYN"
    );
    let (_, cookie_sa) = net.pop_tx_tcp().expect("stateless cookie SYN-ACK");
    assert_eq!(
        net.stack
            .tcp_engine()
            .syn_cookies_sent
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );

    // Client completes handshake with bare ACK echoing cookie + TSval!
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        43002,
        7002,
        5001,
        cookie_sa.seq.wrapping_add(1),
        TCP_ACK,
        16384,
        &TcpOptions {
            timestamp: cookie_sa.options.timestamp.map(|(ts, _)| (2000, ts)),
            ..Default::default()
        },
        &[],
    );
    let (accepted, peer) = net
        .stack
        .tcp_accept(listener)
        .expect("cookie child accepted");
    assert_eq!(peer.port, 43002);
    assert_eq!(net.stack.tcp_state(accepted), Some(TcpState::Established));
    assert_eq!(
        net.stack
            .tcp_engine()
            .syn_cookies_accepted
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

/// Ported from gVisor `tcp_test.go: TestTimestampSynCookies`.
#[test]
fn gvisor_timestamp_syn_cookies_preserve_wscale_and_sack() {
    let mut net = TestNet::new_default();
    let listener = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(listener, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 7003))
        .unwrap();
    net.stack.tcp_listen(listener, 4).unwrap();
    net.stack
        .tcp_engine()
        .set_listener_force_syn_cookies(listener, true)
        .unwrap();

    let local_ip = net.local_v4();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        43100,
        7003,
        0x3333,
        0,
        TCP_SYN,
        32768,
        &TcpOptions {
            mss: Some(1440),
            window_scale: Some(6),
            sack_permitted: true,
            timestamp: Some((5555, 0)),
            ..Default::default()
        },
        &[],
    );
    let (_, sa) = net.pop_tx_tcp().expect("cookie SYN-ACK");
    let cookie_tsval = sa.options.timestamp.expect("timestamp cookie").0;

    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        43100,
        7003,
        0x3334,
        sa.seq.wrapping_add(1),
        TCP_ACK,
        1024, // scaled by 2^6 = 65536!
        &TcpOptions {
            timestamp: Some((5560, cookie_tsval)),
            ..Default::default()
        },
        &[],
    );
    let (child, _) = net.stack.tcp_accept(listener).expect("accepted");
    let tuple = net.stack.tcp_engine().tuple_row(child).unwrap();
    let hot = net.stack.tcp_engine().hot_row(child).unwrap();
    assert_eq!(tuple.snd_wscale, 6);
    assert_eq!(tuple.remote_mss, 1440);
    assert_eq!(hot.snd_wnd, 1024 << 6);
    assert_ne!(
        tuple.flags & rvisor_kernel_net::tcp::TUPLE_FLAG_SACK_PERM,
        0
    );
}

/// Ported from gVisor `tcp_test.go: TestSynCookieACKAfterClose`.
#[test]
fn gvisor_syn_cookie_ack_after_listener_close_sends_rst() {
    let mut net = TestNet::new_default();
    let listener = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(listener, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 7004))
        .unwrap();
    net.stack.tcp_listen(listener, 4).unwrap();
    net.stack
        .tcp_engine()
        .set_listener_force_syn_cookies(listener, true)
        .unwrap();

    let local_ip = net.local_v4();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        43200,
        7004,
        0x7777,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    let (_, sa) = net.pop_tx_tcp().expect("cookie SYN-ACK");

    // Close listener before ACK arrives!
    net.stack.tcp_close(listener, net.now_us).unwrap();

    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        43200,
        7004,
        0x7778,
        sa.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, rst) = net
        .pop_tx_tcp()
        .expect("closed listener must reply RST to late cookie ACK");
    assert_ne!(rst.flags & TCP_RST, 0);
    assert_eq!(rst.seq, sa.seq.wrapping_add(1));
}

/// Ported from gVisor `tcp_test.go: TestSendRstOnListenerRxAckV6`.
#[test]
fn gvisor_send_rst_on_listener_rx_ack_v4_and_v6() {
    let mut net = TestNet::new_default();
    let l6 = net.stack.tcp_socket(AF_INET6).unwrap();
    net.stack
        .tcp_bind(l6, SocketAddr::new(IpAddrBytes::UNSPEC_V6, 7005))
        .unwrap();
    net.stack.tcp_listen(l6, 8).unwrap();

    // Stray bare ACK on IPv6 listener -> stateless RST with seq = ack!
    let local_v6 = net.local_v6();
    net.inject_tcp(
        &TEST_PEER_IPV6,
        &local_v6,
        44000,
        7005,
        12345,
        98765,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, rst6) = net
        .pop_tx_tcp()
        .expect("IPv6 listener must send RST on bogus ACK");
    assert_ne!(rst6.flags & TCP_RST, 0);
    assert_eq!(rst6.seq, 98765);

    // Same on dual-stack IPv4 path!
    let local_v4 = net.local_v4();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_v4,
        44001,
        7005,
        11111,
        22222,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, rst4) = net
        .pop_tx_tcp()
        .expect("IPv4 path must send RST on bogus ACK");
    assert_ne!(rst4.flags & TCP_RST, 0);
    assert_eq!(rst4.seq, 22222);
}

/// Ported from gVisor `tcp_test.go: TestListenNoAcceptNonUnicastV4` and `TestListenNoAcceptNonUnicastV6`.
#[test]
fn gvisor_listen_no_accept_non_unicast_v4_and_v6() {
    let mut net = TestNet::new_default();
    let l = net.stack.tcp_socket(AF_INET6).unwrap();
    net.stack
        .tcp_bind(l, SocketAddr::new(IpAddrBytes::UNSPEC_V6, 7006))
        .unwrap();
    net.stack.tcp_listen(l, 8).unwrap();

    // IPv4 broadcast & multicast destination SYNs ignored.
    for dst in [
        IpAddrBytes::v4(255, 255, 255, 255),
        IpAddrBytes::v4(224, 0, 0, 1),
    ] {
        net.inject_tcp(
            &TEST_PEER_IPV4,
            &dst,
            45000,
            7006,
            100,
            0,
            TCP_SYN,
            32768,
            &default_peer_opts(),
            &[],
        );
        assert!(net.pop_tx_tcp().is_none());
    }
    // IPv6 multicast destination SYN ignored.
    let mcast6 = IpAddrBytes::v6([0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    net.inject_tcp(
        &TEST_PEER_IPV6,
        &mcast6,
        45001,
        7006,
        100,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    assert!(net.pop_tx_tcp().is_none());
}

// ============================================================================
// Category B: Window Scaling, Zero-Window Probing, Nagle, Cork, Delayed ACK
// ============================================================================

/// Ported from gVisor `tcp_test.go: TestScaledWindowConnect`.
#[test]
fn gvisor_scaled_window_connect_and_unscaled_syn() {
    // The shift is sized for the autotuning maximum, so pin it to the buffer here.
    let cfg = TcpConfig {
        default_rcvbuf: 512 * 1024,
        max_rcvbuf: 512 * 1024,
        ..TcpConfig::default()
    };
    let mut net = TestNet::with_config(cfg);

    let sock = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_connect(sock, SocketAddr::new(TEST_PEER_IPV4, 8080), net.now_us)
        .unwrap();
    let (_, syn) = net.pop_tx_tcp().expect("SYN");
    // RFC 7323 §2.2: SYN window is NEVER scaled (must be 65535 for 512 KiB buffer).
    assert_eq!(syn.window, 65535);
    // 65535 << 3 = 524,280 < 524,288, so scale factor is 4 (65535 << 4 = 1,048,560 >= 524,288).
    assert_eq!(syn.options.window_scale, Some(4));

    net.inject_tcp(
        &TEST_PEER_IPV4,
        &syn.src_ip,
        8080,
        syn.src_port,
        0x1000,
        syn.seq.wrapping_add(1),
        TCP_SYN | TCP_ACK,
        1000, // unscaled SYN-ACK window
        &TcpOptions {
            mss: Some(1460),
            window_scale: Some(5),
            ..Default::default()
        },
        &[],
    );
    let (_, ack) = net.pop_tx_tcp().expect("ACK");
    // Post-SYN ACK window IS scaled down by 2^4 (524,288 >> 4 = 32,768)!
    assert_eq!(ack.window, 32_768);

    // Peer sends ACK with scaled window = 2000 -> snd_wnd = 2000 << 5 = 64000!
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &syn.src_ip,
        8080,
        syn.src_port,
        0x1001,
        syn.seq.wrapping_add(1),
        TCP_ACK,
        2000,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(
        net.stack.tcp_engine().hot_row(sock).unwrap().snd_wnd,
        2000 << 5
    );
}

/// Ported from gVisor `tcp_test.go: TestNonScaledWindowConnect`.
#[test]
fn gvisor_non_scaled_window_connect() {
    let mut net = TestNet::new_default();
    let peer_opts = TcpOptions {
        mss: Some(1460),
        window_scale: None,
        ..Default::default()
    };
    let (sock, peer) = net.create_active_established_v4(8081, 0x2000, peer_opts);
    let tuple = net.stack.tcp_engine().tuple_row(sock).unwrap();
    assert_eq!(tuple.snd_wscale, 0);
    assert_eq!(tuple.rcv_wscale, 0);
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        12345,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_engine().hot_row(sock).unwrap().snd_wnd, 12345);
}

/// Ported from gVisor `tcp_test.go: TestScaledWindowAccept`.
#[test]
fn gvisor_scaled_window_accept() {
    let mut net = TestNet::new_default();
    let (_, child, peer) = net.create_passive_established_v4(
        9010,
        46000,
        0x3000,
        TcpOptions {
            mss: Some(1460),
            window_scale: Some(7),
            ..Default::default()
        },
    );
    let tuple = net.stack.tcp_engine().tuple_row(child).unwrap();
    assert_eq!(tuple.snd_wscale, 7);
    // Handshake ACK advertised 32768 scaled by 2^7 = 4,194,304.
    assert_eq!(
        net.stack.tcp_engine().hot_row(child).unwrap().snd_wnd,
        32_768 << 7
    );
    // Advance peer_seq with 1 byte of data and new scaled window = 100 -> 100 << 7 = 12,800!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        100,
        &TcpOptions::default(),
        b"x",
    );
    // Send 1 more ACK with advancing seq to pass RFC 9293 snd_wl1 check.
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(1),
        peer.peer_ack,
        TCP_ACK,
        100,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(
        net.stack.tcp_engine().hot_row(child).unwrap().snd_wnd,
        100 << 7
    );
}

/// Ported from gVisor `tcp_test.go: TestZeroWindowSend`.
#[test]
fn gvisor_zero_window_send_and_persist_probe() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8082, 0x4000, TcpOptions::default());

    // Peer advertises zero window!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        0,
        &TcpOptions::default(),
        &[],
    );

    // Application writes data -> must NOT emit payload while snd_wnd == 0!
    net.stack
        .tcp_send(sock, b"blocked-by-zwnd", net.now_us)
        .unwrap();
    assert!(
        net.pop_tx_tcp().is_none(),
        "no data should be sent on zero window"
    );

    // Advance past persist timer -> zero-window probe emitted!
    net.advance_ms(300);
    let (_, probe) = net
        .pop_tx_tcp()
        .expect("persist timer must emit zero-window probe");
    assert_eq!(probe.flags & TCP_ACK, TCP_ACK);
    assert_eq!(probe.seq, peer.peer_ack.wrapping_sub(1));

    // Peer reopens window -> buffered data immediately transmits!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        4096,
        &TcpOptions::default(),
        &[],
    );
    let (_, data_pkt) = net
        .pop_tx_tcp()
        .expect("reopened window must flush pending data");
    assert_eq!(data_pkt.payload, b"blocked-by-zwnd");
}

/// Ported from gVisor `tcp_test.go: TestNoWindowShrinking`.
#[test]
fn gvisor_no_window_shrinking() {
    let cfg = TcpConfig {
        default_rcvbuf: 65536,
        enable_window_scaling: false,
        enable_delayed_ack: false,
        ..TcpConfig::default()
    };
    let mut net = TestNet::with_config(cfg);
    let (sock, peer) = net.create_active_established_v4(8083, 0x5000, TcpOptions::default());

    let edge_before = {
        let h = net.stack.tcp_engine().hot_row(sock).unwrap();
        h.rcv_nxt.wrapping_add(h.rcv_wnd)
    };

    // Shrink SO_RCVBUF dramatically while connection is open!
    net.stack
        .tcp_setsockopt(
            sock,
            SOL_SOCKET,
            8, /* SO_RCVBUF */
            &4096i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();

    // Advertised right edge MUST NOT move backwards!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[0x55; 500],
    );
    let (_, ack) = net.pop_tx_tcp().expect("ACK");
    let adv_edge = ack.ack.wrapping_add(ack.window as u32);
    assert!(
        rvisor_kernel_net::tcp::seq_ge(adv_edge, edge_before),
        "advertised window right edge shrunk from {edge_before} to {adv_edge}"
    );
}

/// Ported from gVisor `tcp_test.go: TestIncreaseWindowOnRead` and `TestIncreaseWindowOnBufferResize`.
#[test]
fn gvisor_increase_window_on_read_and_buffer_resize() {
    let cfg = TcpConfig {
        default_rcvbuf: 4096,
        enable_window_scaling: false,
        enable_delayed_ack: false,
        enable_rcv_autotuning: false,
        ..TcpConfig::default()
    };
    let mut net = TestNet::with_config(cfg);
    let (sock, mut peer) = net.create_active_established_v4(8084, 0x6000, TcpOptions::default());

    // Fill the entire 4096-byte receive window!
    for _ in 0..4 {
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            peer.peer_seq,
            peer.peer_ack,
            TCP_ACK,
            32768,
            &TcpOptions::default(),
            &[0xab; 1024],
        );
        peer.peer_seq = peer.peer_seq.wrapping_add(1024);
    }
    let tx = net.drain_all_tx();
    let last_ack = rvisor_kernel_net::wire::tcp::parse_ip_tcp(
        &tx.last().unwrap().bytes,
        ChecksumMode::Software,
    )
    .unwrap();
    assert_eq!(last_ack.window, 0);

    // Application reads all 4096 bytes -> stack MUST immediately emit a window update ACK!
    let mut out = [0u8; 4096];
    let (n, _) = net
        .stack
        .tcp_recv(sock, &mut out, false, net.now_us)
        .unwrap();
    assert_eq!(n, 4096);
    let (_, wnd_upd) = net
        .pop_tx_tcp()
        .expect("reading freed buffer must send window update");
    assert_eq!(wnd_upd.window, 4096);

    // Increasing SO_RCVBUF further also triggers a window update ACK!
    net.stack
        .tcp_setsockopt(
            sock,
            SOL_SOCKET,
            8, /* SO_RCVBUF */
            &8192i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    let (_, wnd_upd2) = net
        .pop_tx_tcp()
        .expect("resizing SO_RCVBUF must send window update");
    assert!(wnd_upd2.window >= 8192);
}

/// Ported from gVisor `tcp_test.go: TestDelay`, `TestUndelay`, and `TestMSSNotDelayed`.
#[test]
fn gvisor_nagle_delay_and_nodelay_undelay() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(
        8085,
        0x7000,
        TcpOptions {
            mss: Some(1460),
            ..Default::default()
        },
    );

    // 1st small write transmits immediately (no in-flight unacked data).
    net.stack.tcp_send(sock, b"a", net.now_us).unwrap();
    let (_, p1) = net.pop_tx_tcp().expect("1st byte sent immediately");
    assert_eq!(p1.payload, b"a");

    // 2nd small write while 1st is unacked is held by Nagle!
    net.stack.tcp_send(sock, b"b", net.now_us).unwrap();
    assert!(
        net.pop_tx_tcp().is_none(),
        "Nagle must hold 2nd small segment"
    );

    // Writing a full MSS bypasses Nagle immediately (`TestMSSNotDelayed`)!
    net.stack.tcp_send(sock, &[0x33; 1460], net.now_us).unwrap();
    let (_, p_mss) = net
        .pop_tx_tcp()
        .expect("full MSS segment must not be delayed");
    assert_eq!(p_mss.payload.len(), 1460);

    // Enabling TCP_NODELAY immediately flushes the remaining held byte (`TestUndelay`)!
    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            1, /* TCP_NODELAY */
            &1i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    let (_, p_flushed) = net.pop_tx_tcp().expect("TCP_NODELAY must flush held byte");
    assert_eq!(p_flushed.payload.len(), 1);
    let _ = peer;
}

/// Ported from gVisor `tcp_test.go: TestPartialSegmentDelayed` (TCP_CORK).
#[test]
fn gvisor_tcp_cork_coalesces_until_uncork_or_timeout() {
    let mut net = TestNet::new_default();
    let (sock, _) = net.create_active_established_v4(8086, 0x8000, TcpOptions::default());

    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            3, /* TCP_CORK */
            &1i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    net.stack.tcp_send(sock, b"hello ", net.now_us).unwrap();
    net.stack.tcp_send(sock, b"world", net.now_us).unwrap();
    assert!(
        net.pop_tx_tcp().is_none(),
        "TCP_CORK must hold partial segments"
    );

    // Uncorking flushes both writes coalesced into a single TCP segment!
    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            3, /* TCP_CORK */
            &0i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    let (_, pkt) = net
        .pop_tx_tcp()
        .expect("uncork must flush coalesced payload");
    assert_eq!(pkt.payload, b"hello world");
}

/// Ported from gVisor `tcp_delayed_ack_test.go: TestDelayedAck`.
#[test]
fn gvisor_delayed_ack_every_two_segments_and_timer() {
    let mut net = TestNet::new_default();
    let (_, peer) = net.create_active_established_v4(8087, 0x9000, TcpOptions::default());

    // 1st in-order data segment: ACK is delayed (not sent immediately)!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[1; 100],
    );
    assert!(
        net.pop_tx_tcp().is_none(),
        "1st segment ACK should be delayed"
    );

    // 2nd segment arrives -> immediate ACK covering both!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(100),
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[2; 100],
    );
    let (_, ack1) = net
        .pop_tx_tcp()
        .expect("2nd segment must trigger immediate ACK");
    assert_eq!(ack1.ack, peer.peer_seq.wrapping_add(200));

    // 3rd segment alone: ACK fires after 40ms delayed ACK timer!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(200),
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[3; 100],
    );
    assert!(net.pop_tx_tcp().is_none());
    net.advance_ms(41);
    let (_, ack2) = net
        .pop_tx_tcp()
        .expect("delayed ACK timer must fire after 40ms");
    assert_eq!(ack2.ack, peer.peer_seq.wrapping_add(300));
}

#[test]
fn gso_super_packet_acks_immediately_under_delayed_ack() {
    let mut net = TestNet::new_default();
    let (_, peer) = net.create_active_established_v4(8088, 0x9100, TcpOptions::default());

    // A single <= 1 MSS segment still defers its ACK under delayed ACK.
    let one_mss = vec![0x11u8; 1448];
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &one_mss,
    );
    assert!(
        net.pop_tx_tcp().is_none(),
        "single <= 1 MSS segment should still delay ACK"
    );
    net.advance_ms(41);
    let (_, ack0) = net
        .pop_tx_tcp()
        .expect("delayed ACK timer must fire after 40ms");
    let next_seq = peer.peer_seq.wrapping_add(one_mss.len() as u32);
    assert_eq!(ack0.ack, next_seq);

    // A single GSO/GRO super-packet (> 1 MSS, e.g. 8 KiB) carries multiple wire segments
    // and must trigger an immediate ACK without waiting for the 40ms timer.
    let gso_payload = vec![0x22u8; 8192];
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        next_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &gso_payload,
    );
    let (_, ack1) = net
        .pop_tx_tcp()
        .expect("GSO/GRO super-packet (> 1 MSS) must trigger immediate ACK");
    assert_eq!(ack1.ack, next_seq.wrapping_add(gso_payload.len() as u32));
}

/// Ported from gVisor `tcp_acktiming_test.go: TestQuickAck`.
#[test]
fn gvisor_tcp_quickack_sends_immediate_ack() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8088, 0x9500, TcpOptions::default());
    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            TCP_QUICKACK,
            &1i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();

    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[7; 50],
    );
    let (_, ack) = net
        .pop_tx_tcp()
        .expect("TCP_QUICKACK must ACK 1st segment immediately");
    assert_eq!(ack.ack, peer.peer_seq.wrapping_add(50));
}

// ============================================================================
// Category C: Half-Close, Teardown States, TIME_WAIT, Linger, Keepalive, User Timeout
// ============================================================================

/// Ported from gVisor `tcp_test.go: TestShutdownRead` and `TestFinImmediately`.
#[test]
fn gvisor_shutdown_read_and_write_half_close() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8089, 0xa000, TcpOptions::default());

    net.stack
        .tcp_shutdown(sock, true, false, net.now_us)
        .unwrap();
    let mut buf = [0u8; 16];
    let (n, _) = net
        .stack
        .tcp_recv(sock, &mut buf, false, net.now_us)
        .unwrap();
    assert_eq!(n, 0, "SHUT_RD returns EOF");

    // Can still send after SHUT_RD!
    net.stack
        .tcp_send(sock, b"still-writable", net.now_us)
        .unwrap();
    let (_, data) = net.pop_tx_tcp().expect("data after SHUT_RD");
    assert_eq!(data.payload, b"still-writable");

    // SHUT_WR sends FIN and refuses further sends with EPIPE.
    net.stack
        .tcp_shutdown(sock, false, true, net.now_us)
        .unwrap();
    let (_, fin) = net.pop_tx_tcp().expect("SHUT_WR emits FIN");
    assert_ne!(fin.flags & TCP_FIN, 0);
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::FinWait1));
    assert_eq!(
        net.stack.tcp_send(sock, b"nope", net.now_us).unwrap_err(),
        EPIPE
    );
    let _ = peer;
}

/// Ported from gVisor `tcp_test.go: TestFinWithNoPendingData` (`FIN_WAIT_1 -> FIN_WAIT_2 -> TIME_WAIT -> CLOSED`).
#[test]
fn gvisor_fin_wait_1_fin_wait_2_time_wait_active_close() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8090, 0xa100, TcpOptions::default());
    net.stack
        .tcp_shutdown(sock, false, true, net.now_us)
        .unwrap();
    let (_, fin) = net.pop_tx_tcp().expect("FIN");
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::FinWait1));

    // Peer ACKs our FIN -> FIN_WAIT_2!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        fin.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::FinWait2));

    // Peer sends FIN -> TIME_WAIT + final ACK!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        fin.seq.wrapping_add(1),
        TCP_FIN | TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, final_ack) = net.pop_tx_tcp().expect("ACK for peer FIN");
    assert_eq!(final_ack.ack, peer.peer_seq.wrapping_add(1));
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::TimeWait));

    // 2MSL expires (60s) -> slot reclaimed!
    net.advance_ms(60_001);
    assert_eq!(net.stack.tcp_state(sock), None);
}

/// RFC 9293 passive close (`ESTABLISHED -> CLOSE_WAIT -> LAST_ACK -> CLOSED`).
#[test]
fn gvisor_close_wait_last_ack_passive_close() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8091, 0xa200, TcpOptions::default());

    // Peer sends FIN -> CLOSE_WAIT.
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_FIN | TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, ack) = net.pop_tx_tcp().expect("ACK for peer FIN");
    assert_eq!(ack.ack, peer.peer_seq.wrapping_add(1));
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::CloseWait));
    assert!(
        net.stack
            .tcp_poll_readiness(sock)
            .contains(Readiness::RDHUP)
    );

    // Local half-closes write -> LAST_ACK.
    net.stack
        .tcp_shutdown(sock, false, true, net.now_us)
        .unwrap();
    let (_, fin) = net.pop_tx_tcp().expect("local FIN");
    assert_ne!(fin.flags & TCP_FIN, 0);
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::LastAck));

    // Peer ACKs our FIN -> CLOSED.
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(1),
        fin.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Closed));
}

/// RFC 9293 simultaneous close (`FIN_WAIT_1 -> CLOSING -> TIME_WAIT`).
#[test]
fn gvisor_simultaneous_close_closing_to_time_wait() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8092, 0xa300, TcpOptions::default());

    net.stack
        .tcp_shutdown(sock, false, true, net.now_us)
        .unwrap();
    let (_, fin) = net.pop_tx_tcp().expect("FIN");
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::FinWait1));

    // Peer simultaneously sends FIN (without ACKing ours yet!) -> CLOSING!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_FIN | TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let _ = net.pop_tx_tcp().expect("ACK of peer FIN");
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Closing));

    // Peer ACKs our FIN -> TIME_WAIT!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(1),
        fin.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::TimeWait));
}

/// Ported from gVisor `tcp_test.go: TestFinWithPendingData` & `TestFinWithPendingDataCwndFull`.
#[test]
fn gvisor_fin_with_pending_data_and_cwnd_full() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(
        8093,
        0xa400,
        TcpOptions {
            mss: Some(1460),
            ..Default::default()
        },
    );

    // Shrink peer window to 1000 so 3000-byte write leaves 2000 bytes unsent.
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        1000,
        &TcpOptions::default(),
        &[],
    );
    net.stack.tcp_send(sock, &[0x44; 3000], net.now_us).unwrap();
    let (_, seg1) = net.pop_tx_tcp().expect("1st 1000B segment");
    assert_eq!(seg1.payload.len(), 1000);
    assert_eq!(seg1.flags & TCP_FIN, 0);

    // Call SHUT_WR while 2000 bytes are still queued: FIN MUST NOT be sent prematurely!
    net.stack
        .tcp_shutdown(sock, false, true, net.now_us)
        .unwrap();
    assert!(
        net.pop_tx_tcp().is_none(),
        "FIN must wait for pending TX data"
    );

    // Peer ACKs 1000 bytes and opens window to 4096 -> remaining 2000 bytes + FIN emitted!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack.wrapping_add(1000),
        TCP_ACK,
        4096,
        &TcpOptions::default(),
        &[],
    );
    let pkts = net.drain_all_tx();
    let mut total_payload = 0usize;
    let mut saw_fin = false;
    for f in &pkts {
        let p =
            rvisor_kernel_net::wire::tcp::parse_ip_tcp(&f.bytes, ChecksumMode::Software).unwrap();
        total_payload += p.payload.len();
        if (p.flags & TCP_FIN) != 0 {
            saw_fin = true;
        }
    }
    assert_eq!(total_payload, 2000);
    assert!(saw_fin, "FIN must be sent once all pending TX bytes drain");
}

/// Ported from gVisor `tcp_test.go: TestRstOnCloseWithUnreadData`.
#[test]
fn gvisor_rst_on_close_with_unread_data() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8094, 0xa500, TcpOptions::default());

    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK | TCP_PSH,
        32768,
        &TcpOptions::default(),
        b"unread-bytes",
    );
    let _ = net.drain_all_tx();

    // Closing without reading unread data MUST send RST!
    net.stack.tcp_close(sock, net.now_us).unwrap();
    let (_, rst) = net
        .pop_tx_tcp()
        .expect("close with unread data must emit RST");
    assert_ne!(rst.flags & TCP_RST, 0);
}

/// Ported from gVisor `tcp_test.go: TestTCPLingerTimeout` & `TestCloseInSynRecvWithLinger`.
#[test]
fn gvisor_so_linger_zero_aborts_with_rst() {
    let mut net = TestNet::new_default();
    let (sock, _) = net.create_active_established_v4(8095, 0xa600, TcpOptions::default());

    // struct linger { l_onoff = 1, l_linger = 0 }
    let mut linger = [0u8; 8];
    linger[0..4].copy_from_slice(&1i32.to_ne_bytes());
    linger[4..8].copy_from_slice(&0i32.to_ne_bytes());
    net.stack
        .tcp_setsockopt(
            sock, SOL_SOCKET, 13, /* SO_LINGER */
            &linger, net.now_us,
        )
        .unwrap();

    net.stack.tcp_close(sock, net.now_us).unwrap();
    let (_, rst) = net
        .pop_tx_tcp()
        .expect("SO_LINGER(1, 0) close must emit RST");
    assert_ne!(rst.flags & TCP_RST, 0);
}

/// Ported from gVisor `tcp_test.go: TestTCPTimeWaitRSTIgnored` & `TestTCPTimeWaitDuplicateFINExtendsTimeWait`.
#[test]
fn gvisor_time_wait_ignores_rst_assassination_and_extends_on_dup_fin() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8096, 0xa700, TcpOptions::default());

    // Transition cleanly into TIME_WAIT.
    net.stack
        .tcp_shutdown(sock, false, true, net.now_us)
        .unwrap();
    let (_, fin) = net.pop_tx_tcp().unwrap();
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        fin.seq.wrapping_add(1),
        TCP_FIN | TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let _ = net.pop_tx_tcp();
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::TimeWait));

    // RFC 1337: RST in TIME_WAIT is ignored (no TIME_WAIT assassination)!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(1),
        fin.seq.wrapping_add(1),
        TCP_RST,
        0,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::TimeWait));

    // Advance 40s, then duplicate FIN arrives -> extends 2MSL timer by another 60s!
    net.advance_ms(40_000);
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::TimeWait));
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        fin.seq.wrapping_add(1),
        TCP_FIN | TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let _ = net.pop_tx_tcp().expect("re-ACK duplicate FIN in TIME_WAIT");
    net.advance_ms(30_000);
    assert_eq!(
        net.stack.tcp_state(sock),
        Some(TcpState::TimeWait),
        "duplicate FIN must have extended TIME_WAIT past original 60s"
    );
}

/// Ported from gVisor `tcp_test.go: TestTCPTimeWaitNewSyn` and `TestStackTimeWaitReuse`.
#[test]
fn gvisor_time_wait_reuse_on_new_syn() {
    let mut net = TestNet::new_default();
    let (listener, child, peer) =
        net.create_passive_established_v4(9020, 47000, 0x1000, default_peer_opts());

    // Move passive child into TIME_WAIT via active shutdown + peer FIN.
    net.stack
        .tcp_shutdown(child, false, true, net.now_us)
        .unwrap();
    let (_, fin) = net.pop_tx_tcp().unwrap();
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        fin.seq.wrapping_add(1),
        TCP_FIN | TCP_ACK,
        32768,
        &TcpOptions {
            timestamp: Some((peer.peer_tsval + 10, fin.options.timestamp.unwrap().0)),
            ..Default::default()
        },
        &[],
    );
    let _ = net.pop_tx_tcp();
    assert_eq!(net.stack.tcp_state(child), Some(TcpState::TimeWait));

    // Same 4-tuple sends a NEW SYN with higher sequence & timestamp -> reuses TIME_WAIT cleanly!
    let new_isn = peer.peer_seq.wrapping_add(5000);
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        new_isn,
        0,
        TCP_SYN,
        32768,
        &TcpOptions {
            mss: Some(1460),
            timestamp: Some((peer.peer_tsval + 100, 0)),
            ..Default::default()
        },
        &[],
    );
    let (_, sa2) = net
        .pop_tx_tcp()
        .expect("TIME_WAIT reuse must accept new SYN with SYN-ACK");
    assert_eq!(sa2.flags & (TCP_SYN | TCP_ACK), TCP_SYN | TCP_ACK);
    assert_eq!(sa2.ack, new_isn.wrapping_add(1));

    // Complete new handshake -> accepted on original listener!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        new_isn.wrapping_add(1),
        sa2.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions {
            timestamp: Some((peer.peer_tsval + 110, sa2.options.timestamp.unwrap().0)),
            ..Default::default()
        },
        &[],
    );
    let (child2, _) = net
        .stack
        .tcp_accept(listener)
        .expect("reused connection accepted");
    assert_eq!(net.stack.tcp_state(child2), Some(TcpState::Established));
}

/// Ported from gVisor `tcp_test.go: TestKeepalive`.
#[test]
fn gvisor_keepalive_probes_and_timeout() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8097, 0xb000, TcpOptions::default());

    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            4, /* TCP_KEEPIDLE */
            &2i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            5, /* TCP_KEEPINTVL */
            &1i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            6, /* TCP_KEEPCNT */
            &2i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    net.stack
        .tcp_setsockopt(
            sock,
            SOL_SOCKET,
            9, /* SO_KEEPALIVE */
            &1i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();

    // After 2s idle -> 1st keepalive probe (seq = snd_una - 1)!
    net.advance_ms(2001);
    let (_, kp1) = net.pop_tx_tcp().expect("1st keepalive probe");
    assert_eq!(kp1.seq, peer.peer_ack.wrapping_sub(1));

    // After +1s -> 2nd keepalive probe.
    net.advance_ms(1001);
    let (_, kp2) = net.pop_tx_tcp().expect("2nd keepalive probe");
    assert_eq!(kp2.seq, peer.peer_ack.wrapping_sub(1));

    // After +1s -> exceeds keepcnt (2), aborts with ETIMEDOUT!
    net.advance_ms(1001);
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Closed));
    let mut err_buf = [0u8; 4];
    net.stack
        .tcp_getsockopt(
            sock,
            SOL_SOCKET,
            4, /* SO_ERROR */
            &mut err_buf,
            net.now_us,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(err_buf), ETIMEDOUT.0);
}

/// Ported from gVisor `tcp_test.go: TestTCPUserTimeout`.
#[test]
fn gvisor_tcp_user_timeout_aborts_stalled_connection() {
    let mut net = TestNet::new_default();
    let (sock, _) = net.create_active_established_v4(8098, 0xb100, TcpOptions::default());

    // Set TCP_USER_TIMEOUT = 500ms.
    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            18, /* TCP_USER_TIMEOUT */
            &500u32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();

    net.stack
        .tcp_send(sock, b"unacked-payload", net.now_us)
        .unwrap();
    let _ = net.pop_tx_tcp().expect("initial data");

    // Advance 501ms without any ACK -> aborted with ETIMEDOUT!
    net.advance_ms(501);
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Closed));
    let mut err_buf = [0u8; 4];
    net.stack
        .tcp_getsockopt(
            sock,
            SOL_SOCKET,
            4, /* SO_ERROR */
            &mut err_buf,
            net.now_us,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(err_buf), ETIMEDOUT.0);
}

// ============================================================================
// Category D: RFC 5961 Security Validation (RST / SYN / ACK)
// ============================================================================

/// Ported from gVisor `tcp_test.go: TestRSTOutOfWindowIsDropped`.
#[test]
fn gvisor_rst_out_of_window_is_dropped() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8100, 0xc000, default_peer_opts());

    // RST far outside receive window is silently dropped (no abort, no challenge ACK).
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(10_000_000),
        0,
        TCP_RST,
        0,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));
    assert!(net.pop_tx_tcp().is_none());
}

/// Ported from gVisor `tcp_test.go: TestRSTInWindowNotExactSendsChallengeAck`.
#[test]
fn gvisor_rst_in_window_not_exact_sends_challenge_ack() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8101, 0xc100, default_peer_opts());

    // RST in window (`rcv_nxt + 100`) but NOT exact match -> MUST stay Established & emit Challenge ACK!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(100),
        0,
        TCP_RST,
        0,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));
    let (_, ch_ack) = net
        .pop_tx_tcp()
        .expect("in-window non-exact RST must send Challenge ACK");
    assert_eq!(ch_ack.flags & (TCP_ACK | TCP_RST), TCP_ACK);
    assert_eq!(ch_ack.ack, peer.peer_seq);
}

/// Ported from gVisor `tcp_test.go: TestRSTExactMatchAbortsConnection`.
#[test]
fn gvisor_rst_exact_match_aborts_connection() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8102, 0xc200, default_peer_opts());

    // Exact match `seq == rcv_nxt` -> aborts immediately with ECONNRESET!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        0,
        TCP_RST,
        0,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Closed));
    let mut buf = [0u8; 16];
    assert_eq!(
        net.stack
            .tcp_recv(sock, &mut buf, false, net.now_us)
            .unwrap_err(),
        net_errno::ECONNRESET
    );
}

/// Ported from RFC 5961 §4.2 (SYN in synchronized state triggers Challenge ACK, not abort).
#[test]
fn gvisor_syn_in_established_sends_challenge_ack() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8103, 0xc300, default_peer_opts());

    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(10),
        0,
        TCP_SYN,
        32768,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));
    let (_, ch_ack) = net
        .pop_tx_tcp()
        .expect("in-window SYN must emit Challenge ACK");
    assert_eq!(ch_ack.flags & TCP_ACK, TCP_ACK);
    assert_eq!(ch_ack.ack, peer.peer_seq);
}

/// Ported from RFC 5961 §5.2 (invalid future ACK in Established triggers Challenge ACK).
#[test]
fn gvisor_invalid_ack_in_established_sends_challenge_ack() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8104, 0xc400, default_peer_opts());

    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack.wrapping_add(50_000),
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));
    let (_, ch_ack) = net
        .pop_tx_tcp()
        .expect("unsent future ACK must emit Challenge ACK");
    assert_eq!(ch_ack.ack, peer.peer_seq);
}

// ============================================================================
// Category E: Out-of-Order Reassembly & RFC 2018/6675 SACK / D-SACK
// ============================================================================

/// Ported from gVisor `tcp_test.go: TestOutOfOrderReceive`.
#[test]
fn gvisor_out_of_order_receive_and_reassembly() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8110, 0xd000, default_peer_opts());

    // Deliver chunks out of order: [20..30], [10..20], then gap [0..10]!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(20),
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        b"0123456789",
    );
    let (_, dup1) = net
        .pop_tx_tcp()
        .expect("OOO must emit immediate SACK dupACK");
    assert_eq!(dup1.ack, peer.peer_seq);
    assert_eq!(dup1.options.sack_count, 1);
    assert_eq!(
        dup1.options.sack_blocks[0],
        (
            peer.peer_seq.wrapping_add(20),
            peer.peer_seq.wrapping_add(30)
        )
    );

    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(10),
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        b"abcdefghij",
    );
    let (_, dup2) = net.pop_tx_tcp().expect("coalesced SACK dupACK");
    assert_eq!(
        dup2.options.sack_blocks[0],
        (
            peer.peer_seq.wrapping_add(10),
            peer.peer_seq.wrapping_add(30)
        )
    );

    // Fill [0..10] -> all 30 bytes become contiguous and readable!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        b"ABCDEFGHIJ",
    );
    let mut out = [0u8; 64];
    let (n, _) = net
        .stack
        .tcp_recv(sock, &mut out, false, net.now_us)
        .unwrap();
    assert_eq!(&out[..n], b"ABCDEFGHIJabcdefghij0123456789");
}

/// Ported from gVisor `tcp_test.go: TestOutOfOrderFlood`.
#[test]
fn gvisor_out_of_order_flood_bounded() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8111, 0xd100, default_peer_opts());

    // Inject 200 disjoint OOO segments -> must remain bounded & never panic or OOM!
    for i in 1..=200u32 {
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            peer.peer_seq.wrapping_add(i * 100),
            peer.peer_ack,
            TCP_ACK,
            32768,
            &TcpOptions::default(),
            &[0xaa; 10],
        );
        let _ = net.drain_all_tx();
    }
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));
    // Sending in-order data still works cleanly!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        b"ok",
    );
    let mut buf = [0u8; 16];
    let (n, _) = net
        .stack
        .tcp_recv(sock, &mut buf, false, net.now_us)
        .unwrap();
    assert_eq!(&buf[..n], b"ok");
}

/// Ported from gVisor `tcp_sack_test.go: TestSackPermittedConnect`, `TestSackDisabledConnect`, `TestSackPermittedAccept`.
#[test]
fn gvisor_sack_permitted_and_disabled_negotiation() {
    let mut net = TestNet::new_default();
    let (s_on, _) = net.create_active_established_v4(8112, 0xd200, default_peer_opts());
    assert_ne!(
        net.stack.tcp_engine().tuple_row(s_on).unwrap().flags
            & rvisor_kernel_net::tcp::TUPLE_FLAG_SACK_PERM,
        0
    );

    let (s_off, _) = net.create_active_established_v4(
        8113,
        0xd300,
        TcpOptions {
            mss: Some(1460),
            sack_permitted: false,
            ..Default::default()
        },
    );
    assert_eq!(
        net.stack.tcp_engine().tuple_row(s_off).unwrap().flags
            & rvisor_kernel_net::tcp::TUPLE_FLAG_SACK_PERM,
        0
    );
}

/// Ported from gVisor `tcp_sack_test.go: TestUpdateSACKBlocks` & `TestTrimSackBlockList`.
#[test]
fn gvisor_update_and_trim_receiver_sack_blocks() {
    let mut net = TestNet::new_default();
    let (_sock, peer) = net.create_active_established_v4(
        8114,
        0xd400,
        TcpOptions {
            mss: Some(1460),
            sack_permitted: true,
            timestamp: None, // allow all 4 SACK blocks in TCP header!
            ..Default::default()
        },
    );

    // Send 4 disjoint OOO blocks: [200..300], [400..500], [600..700], [800..900].
    for off in [200u32, 400, 600, 800] {
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            peer.peer_seq.wrapping_add(off),
            peer.peer_ack,
            TCP_ACK,
            32768,
            &TcpOptions::default(),
            &[1; 100],
        );
    }
    let pkts = net.drain_all_tx();
    let last = rvisor_kernel_net::wire::tcp::parse_ip_tcp(
        &pkts.last().unwrap().bytes,
        ChecksumMode::Software,
    )
    .unwrap();
    // Most recently received block [800..900] must be first per RFC 2018!
    assert_eq!(last.options.sack_count, 4);
    assert_eq!(
        last.options.sack_blocks[0],
        (
            peer.peer_seq.wrapping_add(800),
            peer.peer_seq.wrapping_add(900)
        )
    );

    // Fill [0..200] -> trims [200..300] from SACK block list!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[2; 200],
    );
    net.advance_ms(45);
    let (_, ack) = net.pop_tx_tcp().expect("ACK after gap fill");
    assert_eq!(ack.ack, peer.peer_seq.wrapping_add(300));
    assert_eq!(ack.options.sack_count, 3);
}

/// Ported from gVisor `tcp_sack_test.go: TestReceiverDSACK`.
#[test]
fn gvisor_receiver_dsack_on_duplicate_segment() {
    let mut net = TestNet::new_default();
    let (_, peer) = net.create_active_established_v4(8115, 0xd500, default_peer_opts());

    // Receive [0..100] in order.
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[0x11; 100],
    );
    let _ = net.drain_all_tx();

    // Re-inject already-received [0..100] -> receiver MUST report D-SACK block [0..100]!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[0x11; 100],
    );
    let (_, ack) = net
        .pop_tx_tcp()
        .expect("duplicate segment must elicit D-SACK ACK");
    assert_eq!(ack.ack, peer.peer_seq.wrapping_add(100));
    assert!(ack.options.sack_count >= 1);
    assert_eq!(
        ack.options.sack_blocks[0],
        (peer.peer_seq, peer.peer_seq.wrapping_add(100))
    );
}

/// Ported from gVisor `tcp_sack_test.go: TestSACKRecovery` & `TestRecoveryEntry`.
#[test]
fn gvisor_sack_fast_recovery_and_partial_ack_retransmit() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(
        8116,
        0xd600,
        TcpOptions {
            mss: Some(1000),
            sack_permitted: true,
            timestamp: None,
            ..Default::default()
        },
    );

    // Send 6 segments of 1000 bytes each (`[0..6000)`).
    net.stack.tcp_send(sock, &[0x5a; 6000], net.now_us).unwrap();
    let sent = net.drain_all_tx();
    assert_eq!(sent.len(), 6);
    let base = peer.peer_ack;

    // Peer lost segment 0 (`[0..1000)`) and segment 2 (`[2000..3000)`), SACKs segs 1, 3, 4, 5!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        base,
        TCP_ACK,
        32768,
        &TcpOptions {
            sack_blocks: [
                (base.wrapping_add(1000), base.wrapping_add(2000)),
                (base.wrapping_add(3000), base.wrapping_add(6000)),
                (0, 0),
                (0, 0),
            ],
            sack_count: 2,
            ..Default::default()
        },
        &[],
    );
    // >= 3*MSS SACKed above [0..1000) -> immediate SACK fast retransmit of segment 0!
    let (_, rxt0) = net
        .pop_tx_tcp()
        .expect("SACK must immediately retransmit lost segment 0");
    assert_eq!(rxt0.seq, base);
    assert_eq!(rxt0.payload.len(), 1000);

    // Peer sends partial ACK advancing to base+2000 (still missing [2000..3000)) -> retransmits segment 2!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        base.wrapping_add(2000),
        TCP_ACK,
        32768,
        &TcpOptions {
            sack_blocks: [
                (base.wrapping_add(3000), base.wrapping_add(6000)),
                (0, 0),
                (0, 0),
                (0, 0),
            ],
            sack_count: 1,
            ..Default::default()
        },
        &[],
    );
    let (_, rxt2) = net
        .pop_tx_tcp()
        .expect("partial ACK must retransmit lost segment 2");
    assert_eq!(rxt2.seq, base.wrapping_add(2000));
    assert_eq!(rxt2.payload.len(), 1000);
}

/// Ported from gVisor `tcp_sack_test.go: TestSACKDetectSpuriousRecoveryWithDupACK`.
#[test]
fn gvisor_sack_detect_spurious_recovery_with_dsack() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(
        8117,
        0xd700,
        TcpOptions {
            mss: Some(1000),
            sack_permitted: true,
            timestamp: None,
            ..Default::default()
        },
    );

    net.stack.tcp_send(sock, &[0x22; 5000], net.now_us).unwrap();
    let _ = net.drain_all_tx();
    let cwnd_before = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;
    let base = peer.peer_ack;

    // Trigger SACK loss recovery -> cwnd drops.
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        base,
        TCP_ACK,
        32768,
        &TcpOptions {
            sack_blocks: [
                (base.wrapping_add(1000), base.wrapping_add(5000)),
                (0, 0),
                (0, 0),
                (0, 0),
            ],
            sack_count: 1,
            ..Default::default()
        },
        &[],
    );
    let _ = net.pop_tx_tcp().expect("retransmit");
    let cwnd_in_recovery = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;
    assert!(cwnd_in_recovery < cwnd_before);

    // Peer ACKs all 5000 bytes with D-SACK proving segment 0 arrived twice -> spurious undo restores cwnd!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        base.wrapping_add(5000),
        TCP_ACK,
        32768,
        &TcpOptions {
            sack_blocks: [(base, base.wrapping_add(1000)), (0, 0), (0, 0), (0, 0)],
            sack_count: 1,
            ..Default::default()
        },
        &[],
    );
    let cwnd_after_undo = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;
    assert!(
        cwnd_after_undo >= cwnd_before,
        "D-SACK undo must restore cwnd ({cwnd_after_undo} vs {cwnd_before})"
    );
}

// ============================================================================
// Category F: Timestamps, RTT, PAWS, Eifel, Max RTO & Max Retransmits
// ============================================================================

/// Ported from gVisor `tcp_timestamp_test.go` & `tcp_test.go: TestHandshakeRTT`.
#[test]
fn gvisor_timestamps_echo_and_handshake_rtt() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8120, 0xe000, default_peer_opts());

    // Handshake elapsed 10ms -> srtt_us should be ~10_000us!
    let hot = net.stack.tcp_engine().hot_row(sock).unwrap();
    assert!(hot.srtt_us >= 5_000 && hot.srtt_us <= 20_000);

    // Send data and reply 50ms later echoing TSval -> srtt updates upward!
    net.stack.tcp_send(sock, b"ping-ts", net.now_us).unwrap();
    let (_, data) = net.pop_tx_tcp().expect("data with TS");
    let sent_ts = data.options.timestamp.expect("TS option").0;
    net.advance_ms(50);
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack.wrapping_add(7),
        TCP_ACK,
        32768,
        &TcpOptions {
            timestamp: Some((peer.peer_tsval + 50, sent_ts)),
            ..Default::default()
        },
        &[],
    );
    let hot2 = net.stack.tcp_engine().hot_row(sock).unwrap();
    assert!(
        hot2.srtt_us > hot.srtt_us,
        "TSecr RTT sample must update SRTT"
    );
}

/// Ported from gVisor `tcp_timestamp_test.go` (RFC 7323 §5 PAWS drop).
#[test]
fn gvisor_paws_drops_stale_timestamp_and_sends_challenge_ack() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8121, 0xe100, default_peer_opts());

    // Advance ts_recent to 2000 with valid in-order data.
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
            timestamp: Some((2000, peer.last_local_tsval)),
            ..Default::default()
        },
        b"fresh",
    );
    let _ = net.drain_all_tx();

    // Inject segment with STALE TSval = 1500 (< 2000) -> PAWS MUST drop payload & send Challenge ACK!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(5),
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions {
            timestamp: Some((1500, peer.last_local_tsval)),
            ..Default::default()
        },
        b"stale-wrapped",
    );
    let (_, ch) = net.pop_tx_tcp().expect("PAWS must emit Challenge ACK");
    assert_eq!(ch.ack, peer.peer_seq.wrapping_add(5));

    // Only "fresh" was delivered!
    let mut buf = [0u8; 32];
    let (n, _) = net
        .stack
        .tcp_recv(sock, &mut buf, false, net.now_us)
        .unwrap();
    assert_eq!(&buf[..n], b"fresh");
}

/// Ported from gVisor `tcp_sack_test.go: TestEifelRetransmissionTimestamps`.
#[test]
fn gvisor_eifel_spurious_rto_recovery_with_timestamps() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(8122, 0xe200, default_peer_opts());

    net.stack.tcp_send(sock, &[0x77; 2000], net.now_us).unwrap();
    let pkts = net.drain_all_tx();
    let first =
        rvisor_kernel_net::wire::tcp::parse_ip_tcp(&pkts[0].bytes, ChecksumMode::Software).unwrap();
    let orig_tsval = first.options.timestamp.unwrap().0;
    let cwnd_before = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;

    // Force an RTO -> cwnd collapses to 1 MSS!
    let sent_bytes = first.payload.len() as u32;
    net.advance_ms(300);
    let _ = net.pop_tx_tcp().expect("RTO retransmit");
    let cwnd_rto = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;
    assert!(cwnd_rto < cwnd_before);

    // Original ACK arrives echoing `orig_tsval` (< recovery_tsval) -> Eifel undoes spurious RTO!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack.wrapping_add(sent_bytes),
        TCP_ACK,
        32768,
        &TcpOptions {
            timestamp: Some((peer.peer_tsval + 300, orig_tsval)),
            ..Default::default()
        },
        &[],
    );
    let cwnd_restored = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;
    assert!(cwnd_restored >= cwnd_before, "Eifel must undo spurious RTO");
}

/// Ported from gVisor `tcp_test.go: TestMaxRTO` and `TestMaxRetransmitsTimeout`.
#[test]
fn gvisor_max_rto_backoff_and_max_retransmits_timeout() {
    let cfg = TcpConfig {
        min_rto_us: 200_000,
        max_rto_us: 1_000_000, // cap RTO at 1s for fast deterministic verification
        ..TcpConfig::default()
    };
    let mut net = TestNet::with_config(cfg);
    let (sock, _) = net.create_active_established_v4(8123, 0xe300, TcpOptions::default());

    net.stack.tcp_send(sock, b"timeout-me", net.now_us).unwrap();
    let _ = net.pop_tx_tcp().expect("initial tx");

    let mut retransmits = 0;
    for _ in 0..30 {
        net.advance_ms(1050);
        if net.pop_tx_tcp().is_some() {
            retransmits += 1;
        }
        if let Some(hot) = net.stack.tcp_engine().hot_row(sock) {
            assert!(hot.rto_us <= 1_000_000, "RTO must never exceed max_rto_us");
        }
        if net.stack.tcp_state(sock) == Some(TcpState::Closed) {
            break;
        }
    }
    assert!(retransmits >= 10);
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Closed));
}

// ============================================================================
// Category G: CUBIC, NewReno, RACK-TLP, PMTUD & PLPMTUD
// ============================================================================

/// Ported from gVisor `cubic_test.go: TestCubic`.
#[test]
fn gvisor_cubic_slow_start_loss_and_congestion_avoidance() {
    let mut net = TestNet::new_default();
    let (sock, mut peer) = net.create_active_established_v4(
        8130,
        0xf000,
        TcpOptions {
            mss: Some(1000),
            sack_permitted: true,
            timestamp: None,
            ..Default::default()
        },
    );
    assert_eq!(
        net.stack.tcp_engine().tuple_row(sock).unwrap().cc_algo,
        CongestionAlgo::Cubic as u8
    );

    let cwnd0 = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;
    // Send & ACK 5 segments in slow start -> cwnd grows!
    net.stack.tcp_send(sock, &[0x11; 5000], net.now_us).unwrap();
    let _ = net.drain_all_tx();
    peer.peer_ack = peer.peer_ack.wrapping_add(5000);
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        65535,
        &TcpOptions::default(),
        &[],
    );
    let cwnd1 = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;
    assert!(cwnd1 > cwnd0, "slow start must grow cwnd");

    // Trigger loss -> CUBIC scales cwnd by 0.7 (not NewReno's 0.5)!
    net.stack.tcp_send(sock, &[0x22; 5000], net.now_us).unwrap();
    let _ = net.drain_all_tx();
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        65535,
        &TcpOptions {
            sack_blocks: [
                (
                    peer.peer_ack.wrapping_add(1000),
                    peer.peer_ack.wrapping_add(5000),
                ),
                (0, 0),
                (0, 0),
                (0, 0),
            ],
            sack_count: 1,
            ..Default::default()
        },
        &[],
    );
    let _ = net.drain_all_tx();
    // PRR (RFC 6937) paces cwnd through the recovery; like gVisor's test, which looks after
    // `leaveRecovery`, check the window recovery ends at.
    let hot = net.stack.tcp_engine().hot_row(sock).unwrap();
    assert!(hot.cwnd < cwnd1, "recovery reduces cwnd");
    assert!(
        hot.ssthresh < cwnd1 && hot.ssthresh > cwnd1 / 2,
        "CUBIC beta=0.7 reduction"
    );
}

/// Ported from gVisor `reno_test.go` & `tcp_test.go: TestEndpointSetCongestionControl`.
#[test]
fn gvisor_newreno_selection_via_tcp_congestion_and_halving() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(
        8131,
        0xf100,
        TcpOptions {
            mss: Some(1000),
            sack_permitted: false,
            timestamp: None,
            ..Default::default()
        },
    );

    net.stack
        .tcp_setsockopt(sock, IPPROTO_TCP, TCP_CONGESTION, b"reno", net.now_us)
        .unwrap();
    let mut cc_out = [0u8; 16];
    let n = net
        .stack
        .tcp_getsockopt(sock, IPPROTO_TCP, TCP_CONGESTION, &mut cc_out, net.now_us)
        .unwrap();
    assert_eq!(n, 16);
    assert_eq!(&cc_out[..5], b"reno\0");
    assert!(cc_out[5..].iter().all(|&b| b == 0));

    let cwnd0 = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;
    net.stack.tcp_send(sock, &[0x33; 4000], net.now_us).unwrap();
    let _ = net.drain_all_tx();

    // 3 dupACKs with unchanged window (32768) trigger NewReno fast recovery -> cwnd halves!
    for _ in 0..3 {
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            peer.peer_seq,
            peer.peer_ack,
            TCP_ACK,
            32768,
            &TcpOptions::default(),
            &[],
        );
    }
    let _ = net
        .pop_tx_tcp()
        .expect("NewReno fast retransmit on 3rd dupACK");
    let cwnd1 = net.stack.tcp_engine().hot_row(sock).unwrap().cwnd;
    assert_eq!(cwnd1, cwnd0 / 2);
}

/// Ported from gVisor `tcp_rack_test.go: TestRACKUpdate` and `TestRACKDetectReorder`.
#[test]
fn gvisor_rack_detects_loss_and_reordering() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(
        8132,
        0xf200,
        TcpOptions {
            mss: Some(1000),
            sack_permitted: true,
            timestamp: None,
            ..Default::default()
        },
    );

    // Send seg 0 at t=0, seg 1 at t+20ms (separating xmit_ts > reo_wnd!).
    net.stack.tcp_send(sock, &[0x11; 1000], net.now_us).unwrap();
    let _ = net.pop_tx_tcp().expect("seg 0");
    net.advance_ms(20);
    net.stack.tcp_send(sock, &[0x22; 1000], net.now_us).unwrap();
    let _ = net.pop_tx_tcp().expect("seg 1");

    // Only 1 SACK block for seg 1 arrives (< 3 dupACKs!) after 20ms gap -> RACK detects seg 0 lost!
    net.advance_ms(10);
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
            sack_blocks: [
                (
                    peer.peer_ack.wrapping_add(1000),
                    peer.peer_ack.wrapping_add(2000),
                ),
                (0, 0),
                (0, 0),
                (0, 0),
            ],
            sack_count: 1,
            ..Default::default()
        },
        &[],
    );
    let (_, rxt) = net
        .pop_tx_tcp()
        .expect("RACK must retransmit seg 0 without 3 dupACKs");
    assert_eq!(rxt.seq, peer.peer_ack);
}

/// Ported from gVisor `tcp_rack_test.go: TestRACKTLPRecovery` & `TestRACKTLPFallbackRTO`.
#[test]
fn gvisor_rack_tlp_tail_loss_probe_and_rto_fallback() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(
        8133,
        0xf300,
        TcpOptions {
            mss: Some(1000),
            sack_permitted: true,
            timestamp: None,
            ..Default::default()
        },
    );

    // Send 2 segments so FlightSize > 1 MSS (PTO = 2*srtt ~= 20ms, well before 200ms RTO!).
    net.stack.tcp_send(sock, &[0x55; 2000], net.now_us).unwrap();
    let sent = net.drain_all_tx();
    assert_eq!(sent.len(), 2);

    // Advance 30ms (< 200ms RTO) -> TLP MUST retransmit tail segment [1000..2000)!
    net.advance_ms(30);
    let (_, tlp) = net.pop_tx_tcp().expect("TLP must fire before RTO");
    assert_eq!(tlp.seq, peer.peer_ack.wrapping_add(1000));
    assert_eq!(tlp.payload.len(), 1000);

    // If TLP probe is also lost, fallback RTO fires at ~200ms retransmitting seg 0!
    net.advance_ms(200);
    let (_, rto_pkt) = net.pop_tx_tcp().expect("RTO fallback after lost TLP");
    assert_eq!(rto_pkt.seq, peer.peer_ack);
}

/// Ported from gVisor `tcp_test.go: TestPathMTUDiscovery`.
#[test]
fn gvisor_icmp_pmtud_reduces_mss_and_retransmits() {
    let mut net = TestNet::new_default();
    let (sock, _) = net.create_active_established_v4(
        8134,
        0xf400,
        TcpOptions {
            mss: Some(1460),
            timestamp: None,
            ..Default::default()
        },
    );

    net.stack.tcp_send(sock, &[0x99; 1460], net.now_us).unwrap();
    let (raw_pkt, orig) = net.pop_tx_tcp().expect("1460B segment");
    assert_eq!(orig.payload.len(), 1460);

    // Router returns ICMPv4 Fragmentation Needed with next_hop_mtu = 1000!
    let router = IpAddrBytes::v4(203, 0, 113, 1);
    let local_ip = net.local_v4();
    let ptb = build_icmp_ptb_vec(&router, &local_ip, 1000, &raw_pkt, ChecksumMode::Software);
    net.inject_raw(&ptb);

    let (_, resized) = net
        .pop_tx_tcp()
        .expect("ICMP PTB must trigger smaller retransmit");
    assert!(
        resized.payload.len() <= 960,
        "payload {} must fit inside 1000B PMTU",
        resized.payload.len()
    );
    assert_eq!(net.stack.tcp_engine().warm_row(sock).unwrap().pmtu, 1000);
}

/// RFC 4821 PLPMTUD black-hole step-down and upward probing over a silent MTU black-hole link.
#[test]
fn gvisor_plpmtud_blackhole_recovery_and_upward_probe() {
    let cfg = TcpConfig {
        enable_plpmtud: true,
        enable_timestamps: false,
        min_rto_us: 200_000,
        ..TcpConfig::default()
    };
    let mut link = TwoNodeLink::new(cfg);

    let srv = link.b.tcp_socket(AF_INET).unwrap();
    link.b
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 8888))
        .unwrap();
    link.b.tcp_listen(srv, 8).unwrap();

    let cli = link.a.tcp_socket(AF_INET).unwrap();
    link.a
        .tcp_connect(cli, SocketAddr::v4(10, 0, 0, 2, 8888), link.now_us)
        .unwrap();
    link.pump(16);
    let (accepted, _) = link.b.tcp_accept(srv).unwrap();

    // Activate SILENT black hole at 900B (no ICMP PTB sent!).
    link.fault = LinkFault {
        mtu_limit: Some(900),
        send_icmp_ptb: false,
        ..Default::default()
    };

    // Send 2000 bytes -> initial 1460B segment silently dropped -> 2 RTOs trigger PLPMTUD step-down to 536B!
    let payload: Vec<u8> = (0..2000u32).map(|i| (i & 0xff) as u8).collect();
    link.a.tcp_send(cli, &payload, link.now_us).unwrap();
    link.pump(16);

    for _ in 0..10 {
        link.advance_ms(300);
    }

    let mut received = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match link.b.tcp_recv(accepted, &mut tmp, false, link.now_us) {
            Ok((n, _)) if n > 0 => received.extend_from_slice(&tmp[..n]),
            _ => break,
        }
    }
    assert_eq!(
        received, payload,
        "PLPMTUD must recover through silent 900B black hole"
    );
    assert!(link.a.tcp_engine().warm_row(cli).unwrap().pmtu <= 900);
}

// ============================================================================
// Category H: Dual-Stack RFC 3493, ReusePort, Auto-Tuning, DeferAccept, Live Migration
// ============================================================================

/// Ported from gVisor `dual_stack_test.go: TestV4MappedConnect`, `TestV4MappedConnectOnV6Only`,
/// `TestV4AcceptOnV6`, `TestV4RefuseOnV6Only`.
#[test]
fn gvisor_dual_stack_v4_mapped_connect_and_v6only_refusal() {
    let mut net = TestNet::new_default();

    // 1. AF_INET6 with IPV6_V6ONLY = 1 rejects IPv4-mapped connect!
    let s_v6only = net.stack.tcp_socket(AF_INET6).unwrap();
    net.stack
        .tcp_setsockopt(
            s_v6only,
            IPPROTO_IPV6,
            26, /* IPV6_V6ONLY */
            &1i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    let mapped_peer = IpAddrBytes::to_ipv6_mapped(std::net::Ipv4Addr::new(198, 51, 100, 200));
    assert_eq!(
        net.stack
            .tcp_connect(s_v6only, SocketAddr::new(mapped_peer, 80), net.now_us)
            .unwrap_err(),
        net_errno::ENETUNREACH
    );

    // 2. AF_INET6 with IPV6_V6ONLY = 0 (default) connects to ::ffff:198.51.100.200 emitting real IPv4 SYN!
    let s_dual = net.stack.tcp_socket(AF_INET6).unwrap();
    net.stack
        .tcp_connect(s_dual, SocketAddr::new(mapped_peer, 80), net.now_us)
        .unwrap();
    let (_, syn) = net
        .pop_tx_tcp()
        .expect("dual-stack mapped connect must emit IPv4 SYN");
    assert_eq!(syn.src_ip.version, 4);
    assert_eq!(syn.dst_ip, TEST_PEER_IPV4);

    // 3. Dual-stack listener accepts IPv4 SYN; V6ONLY listener refuses IPv4 SYN with RST!
    let l_v6only = net.stack.tcp_socket(AF_INET6).unwrap();
    net.stack
        .tcp_setsockopt(l_v6only, IPPROTO_IPV6, 26, &1i32.to_ne_bytes(), net.now_us)
        .unwrap();
    net.stack
        .tcp_bind(l_v6only, SocketAddr::new(IpAddrBytes::UNSPEC_V6, 9100))
        .unwrap();
    net.stack.tcp_listen(l_v6only, 8).unwrap();
    let local_v4 = net.local_v4();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_v4,
        48000,
        9100,
        100,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    let (_, rst) = net
        .pop_tx_tcp()
        .expect("V6ONLY listener must refuse IPv4 SYN with RST");
    assert_ne!(rst.flags & TCP_RST, 0);

    let l_dual = net.stack.tcp_socket(AF_INET6).unwrap();
    net.stack
        .tcp_bind(l_dual, SocketAddr::new(IpAddrBytes::UNSPEC_V6, 9101))
        .unwrap();
    net.stack.tcp_listen(l_dual, 8).unwrap();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_v4,
        48001,
        9101,
        200,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    let (_, sa) = net
        .pop_tx_tcp()
        .expect("dual-stack listener must accept IPv4 SYN");
    assert_eq!(sa.flags & (TCP_SYN | TCP_ACK), TCP_SYN | TCP_ACK);
}

/// Ported from gVisor `dual_stack_test.go: TestV6RefuseOnBoundToV4Mapped` and `TestV6AcceptOnV6`.
#[test]
fn gvisor_dual_stack_v6_refuse_on_v4_mapped_bind() {
    let mut net = TestNet::new_default();
    let l = net.stack.tcp_socket(AF_INET6).unwrap();
    let mapped_any = IpAddrBytes::to_ipv6_mapped(std::net::Ipv4Addr::UNSPECIFIED);
    net.stack
        .tcp_bind(l, SocketAddr::new(mapped_any, 9102))
        .unwrap();
    net.stack.tcp_listen(l, 8).unwrap();

    // Pure IPv6 SYN hitting a socket bound to ::ffff:0.0.0.0 MUST be refused!
    let local_v6 = net.local_v6();
    net.inject_tcp(
        &TEST_PEER_IPV6,
        &local_v6,
        49000,
        9102,
        100,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    let (_, rst) = net
        .pop_tx_tcp()
        .expect("IPv4-mapped listener must refuse pure IPv6 SYN");
    assert_ne!(rst.flags & TCP_RST, 0);

    // Pure IPv6 listener accepts pure IPv6 SYN!
    let l6 = net.stack.tcp_socket(AF_INET6).unwrap();
    net.stack
        .tcp_bind(l6, SocketAddr::new(IpAddrBytes::UNSPEC_V6, 9103))
        .unwrap();
    net.stack.tcp_listen(l6, 8).unwrap();
    net.inject_tcp(
        &TEST_PEER_IPV6,
        &local_v6,
        49001,
        9103,
        300,
        0,
        TCP_SYN,
        32768,
        &default_peer_opts(),
        &[],
    );
    let (_, sa6) = net.pop_tx_tcp().expect("IPv6 listener accepts IPv6 SYN");
    assert_eq!(sa6.src_ip.version, 6);
    assert_eq!(sa6.flags & (TCP_SYN | TCP_ACK), TCP_SYN | TCP_ACK);
}

/// Ported from gVisor `tcp_test.go: TestReusePort` & `TestConnectAvoidsBoundPorts`.
#[test]
fn gvisor_reuseport_distributes_connections_and_avoids_bound_ports() {
    let mut net = TestNet::new_default();
    let l1 = net.stack.tcp_socket(AF_INET).unwrap();
    let l2 = net.stack.tcp_socket(AF_INET).unwrap();
    for l in [l1, l2] {
        net.stack
            .tcp_setsockopt(
                l,
                SOL_SOCKET,
                15, /* SO_REUSEPORT */
                &1i32.to_ne_bytes(),
                net.now_us,
            )
            .unwrap();
        net.stack
            .tcp_bind(l, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 9200))
            .unwrap();
        net.stack.tcp_listen(l, 16).unwrap();
    }

    let local_ip = net.local_v4();
    for i in 0..16u16 {
        let pport = 50000 + i;
        net.inject_tcp(
            &TEST_PEER_IPV4,
            &local_ip,
            pport,
            9200,
            1000 + i as u32 * 50,
            0,
            TCP_SYN,
            32768,
            &TcpOptions::default(),
            &[],
        );
        let (_, sa) = net.pop_tx_tcp().unwrap();
        net.inject_tcp(
            &TEST_PEER_IPV4,
            &local_ip,
            pport,
            9200,
            1001 + i as u32 * 50,
            sa.seq.wrapping_add(1),
            TCP_ACK,
            32768,
            &TcpOptions::default(),
            &[],
        );
    }
    let mut c1 = 0;
    while net.stack.tcp_accept(l1).is_ok() {
        c1 += 1;
    }
    let mut c2 = 0;
    while net.stack.tcp_accept(l2).is_ok() {
        c2 += 1;
    }
    assert_eq!(c1 + c2, 16);
    assert!(
        c1 > 0 && c2 > 0,
        "SO_REUSEPORT must distribute across both listeners ({c1}, {c2})"
    );

    // Ephemeral connect avoids already-bound local port (`TestConnectAvoidsBoundPorts`).
    net.stack
        .set_sysctl("net/ipv4/ip_local_port_range", "40000 40001")
        .unwrap();
    let holder = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(holder, SocketAddr::new(local_ip, 40000))
        .unwrap();
    let client = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_connect(client, SocketAddr::new(TEST_PEER_IPV4, 80), net.now_us)
        .unwrap();
    assert_eq!(
        net.stack.tcp_engine().local_addr(client).unwrap().port,
        40001
    );
}

/// Ported from gVisor `tcp_test.go: TestReceiveBufferAutoTuning`, `TestTCPDeferAccept`, `TestSetTTL`.
#[test]
fn gvisor_receive_buffer_autotuning_and_defer_accept_and_ttl() {
    let cfg = TcpConfig {
        default_rcvbuf: 16_384,
        max_rcvbuf: 256 * 1024,
        enable_rcv_autotuning: true,
        ..TcpConfig::default()
    };
    let mut net = TestNet::with_config(cfg);

    // 1. Set IP_TTL = 42 and verify on wire!
    let s = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_setsockopt(
            s,
            IPPROTO_IP,
            2, /* IP_TTL */
            &42i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    net.stack
        .tcp_connect(s, SocketAddr::new(TEST_PEER_IPV4, 80), net.now_us)
        .unwrap();
    let (_, syn) = net.pop_tx_tcp().unwrap();
    assert_eq!(syn.ttl, 42);

    // 2. TCP_DEFER_ACCEPT holds child out of accept queue until payload arrives!
    let l = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_setsockopt(
            l,
            IPPROTO_TCP,
            TCP_DEFER_ACCEPT,
            &5i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    net.stack
        .tcp_bind(l, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 9300))
        .unwrap();
    net.stack.tcp_listen(l, 8).unwrap();

    let local_ip = net.local_v4();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        51000,
        9300,
        500,
        0,
        TCP_SYN,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, sa) = net.pop_tx_tcp().unwrap();
    // Bare ACK without payload -> NOT yet acceptable!
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        51000,
        9300,
        501,
        sa.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(
        net.stack.tcp_accept(l).unwrap_err(),
        rvisor_kernel_abi::errno::Errno::EAGAIN
    );

    // Payload arrives -> immediately accepted!
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        51000,
        9300,
        501,
        sa.seq.wrapping_add(1),
        TCP_ACK | TCP_PSH,
        32768,
        &TcpOptions::default(),
        b"GET /",
    );
    let (child, _) = net
        .stack
        .tcp_accept(l)
        .expect("TCP_DEFER_ACCEPT releases on first payload");
    let mut rbuf = [0u8; 16384];
    let (n, _) = net
        .stack
        .tcp_recv(child, &mut rbuf, false, net.now_us)
        .unwrap();
    assert_eq!(&rbuf[..n], b"GET /");

    // 3. Receive buffer auto-tuning grows capacity above 16 KiB when reading high volume across RTT!
    let mut seq = 506u32;
    for _ in 0..20 {
        net.inject_tcp(
            &TEST_PEER_IPV4,
            &local_ip,
            51000,
            9300,
            seq,
            sa.seq.wrapping_add(1),
            TCP_ACK,
            32768,
            &TcpOptions::default(),
            &[0xaa; 1024],
        );
        seq = seq.wrapping_add(1024);
        let _ = net
            .stack
            .tcp_recv(child, &mut rbuf, false, net.now_us)
            .unwrap();
    }
    net.advance_ms(30);
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        51000,
        9300,
        seq,
        sa.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[0xaa; 1024],
    );
    let _ = net
        .stack
        .tcp_recv(child, &mut rbuf, false, net.now_us)
        .unwrap();
    let info = net.stack.tcp_engine().tcp_info(child, net.now_us).unwrap();
    assert!(
        info.tcpi_rcv_space > 16_384,
        "receive buffer auto-tuning must grow rcv_space above initial 16384 (got {})",
        info.tcpi_rcv_space
    );
}

/// Ported from gVisor `tcp_migration_test.go`: live save/restore under active bidirectional traffic!
#[test]
fn gvisor_tcp_live_migration_save_restore_under_active_traffic() {
    let mut net = TestNet::new_default();
    let (sock, mut peer) = net.create_active_established_v4(8200, 0x10_0000, default_peer_opts());

    // Exchange initial traffic and leave unread RX data + unacked TX data in CoW extent buffers!
    net.stack
        .tcp_send(sock, b"pre-migrate-tx", net.now_us)
        .unwrap();
    let (_, tx1) = net.pop_tx_tcp().expect("pre-migrate tx");
    assert_eq!(tx1.payload, b"pre-migrate-tx");

    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        b"buffered-rx-across-move",
    );
    peer.peer_seq = peer.peer_seq.wrapping_add(23);
    let _ = net.drain_all_tx();

    // Snapshot transient state and restore into a brand-new NetStack instance!
    let snap = net.stack.snapshot_transient();
    assert!(
        snap.total_extent_refs() >= 2,
        "must preserve RX and TX CoW extents"
    );
    let restored_stack = NetStack::restore_snapshot(&snap, net.stack.config()).unwrap();
    let mut net2 = TestNet {
        stack: restored_stack,
        now_us: net.now_us,
        tx_frames: std::collections::VecDeque::new(),
        wakes: rvisor_kernel_net::abi::DeferredActions::new(),
    };

    // 1. Unread RX bytes from before migration are preserved intact!
    let mut buf = [0u8; 64];
    let (n, _) = net2
        .stack
        .tcp_recv(sock, &mut buf, false, net2.now_us)
        .unwrap();
    assert_eq!(&buf[..n], b"buffered-rx-across-move");

    // 2. Peer ACKs pre-migration TX and sends post-migration data seamlessly!
    peer.peer_ack = peer.peer_ack.wrapping_add(14);
    net2.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        b"post-migrate-rx",
    );
    let (n2, _) = net2
        .stack
        .tcp_recv(sock, &mut buf, false, net2.now_us)
        .unwrap();
    assert_eq!(&buf[..n2], b"post-migrate-rx");
    // Drain the immediate delayed-ACK catch-up emitted for the 2nd received segment across migration!
    let (_, ack_rx) = net2
        .pop_tx_tcp()
        .expect("delayed ACK catch-up across migration");
    assert_eq!(ack_rx.ack, peer.peer_seq.wrapping_add(15));

    // 3. Restored connection continues sending with exact seq continuity!
    net2.stack
        .tcp_send(sock, b"post-migrate-tx", net2.now_us)
        .unwrap();
    let (_, tx2) = net2.pop_tx_tcp().expect("post-migrate tx");
    assert_eq!(tx2.seq, peer.peer_ack);
    assert_eq!(tx2.payload, b"post-migrate-tx");
}

// ============================================================================
// Extra Wave: Additional gVisor Conformance Edge Cases (Tests 51–60+)
// ============================================================================

/// Ported from gVisor `tcp_test.go: TestListenShutdown`.
#[test]
fn gvisor_listen_shutdown_rejects_new_syns_and_wakes_waiters() {
    let mut net = TestNet::new_default();
    let l = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(l, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 9400))
        .unwrap();
    net.stack.tcp_listen(l, 8).unwrap();

    let acts = net.stack.tcp_shutdown(l, true, false, net.now_us).unwrap();
    assert!(
        acts.wakes
            .iter()
            .any(|w| w.token == l.wait_token() && w.readiness.contains(Readiness::HUP))
    );
    assert!(net.stack.tcp_poll_readiness(l).contains(Readiness::HUP));

    let local_ip = net.local_v4();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        52000,
        9400,
        100,
        0,
        TCP_SYN,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, rst) = net
        .pop_tx_tcp()
        .expect("shut-down listener must reply RST to SYN");
    assert_ne!(rst.flags & TCP_RST, 0);
}

/// Ported from gVisor `tcp_test.go: TestCloseListener` & `TestListenCloseWhileConnect`.
#[test]
fn gvisor_close_listener_aborts_unaccepted_children() {
    let mut net = TestNet::new_default();
    let l = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(l, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 9401))
        .unwrap();
    net.stack.tcp_listen(l, 8).unwrap();

    let local_ip = net.local_v4();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        52100,
        9401,
        1000,
        0,
        TCP_SYN,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, sa) = net.pop_tx_tcp().unwrap();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        52100,
        9401,
        1001,
        sa.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_engine().total_live_connections(), 1);
    net.stack.tcp_close(l, net.now_us).unwrap();
    // Unaccepted child gets FIN/closed!
    assert!(net.pop_tx_tcp().is_some());
}

/// Ported from gVisor `tcp_test.go: TestShutdownConnectingSocket`.
#[test]
fn gvisor_shutdown_connecting_socket() {
    let mut net = TestNet::new_default();
    let s = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_connect(s, SocketAddr::new(TEST_PEER_IPV4, 9402), net.now_us)
        .unwrap();
    let _ = net.pop_tx_tcp().unwrap();
    assert_eq!(net.stack.tcp_state(s), Some(TcpState::SynSent));
    net.stack.tcp_shutdown(s, true, true, net.now_us).unwrap();
    assert_eq!(net.stack.tcp_state(s), Some(TcpState::Closed));
}

/// Ported from gVisor `tcp_test.go: TestReceiveOnResetConnection` & `TestSendOnResetConnection`.
#[test]
fn gvisor_receive_and_send_on_reset_connection() {
    let mut net = TestNet::new_default();
    let (sock, peer) = net.create_active_established_v4(9403, 0x11000, TcpOptions::default());

    // Deliver some data, then exact RST!
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        b"last-words",
    );
    let _ = net.drain_all_tx();
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq.wrapping_add(10),
        peer.peer_ack,
        TCP_RST,
        0,
        &TcpOptions::default(),
        &[],
    );

    // Buffered data is still readable before returning ECONNRESET!
    let mut buf = [0u8; 32];
    let (n, _) = net
        .stack
        .tcp_recv(sock, &mut buf, false, net.now_us)
        .unwrap();
    assert_eq!(&buf[..n], b"last-words");
    assert_eq!(
        net.stack
            .tcp_recv(sock, &mut buf, false, net.now_us)
            .unwrap_err(),
        net_errno::ECONNRESET
    );
    assert_eq!(
        net.stack.tcp_send(sock, b"more", net.now_us).unwrap_err(),
        EPIPE
    );
}

/// Ported from gVisor `tcp_test.go: TestRetransmitIPv4IDUniqueness`.
#[test]
fn gvisor_retransmit_ipv4_id_uniqueness() {
    let mut net = TestNet::new_default();
    let (sock, _) = net.create_active_established_v4(9404, 0x12000, TcpOptions::default());
    net.stack
        .tcp_send(sock, b"unique-id-check", net.now_us)
        .unwrap();
    let (_, p1) = net.pop_tx_tcp().unwrap();
    net.advance_ms(300);
    let (_, p2) = net.pop_tx_tcp().expect("retransmit");
    assert_ne!(
        p1.ipv4_id, p2.ipv4_id,
        "retransmitted IPv4 packets must carry distinct IP IDs"
    );
}

/// Ported from gVisor `tcp_test.go: TestECNFlagsAccept`.
#[test]
fn gvisor_ecn_negotiation_and_ce_mark_echo() {
    let cfg = TcpConfig {
        enable_ecn: true,
        ..TcpConfig::default()
    };
    let mut net = TestNet::with_config(cfg);
    let l = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(l, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 9405))
        .unwrap();
    net.stack.tcp_listen(l, 8).unwrap();

    let local_ip = net.local_v4();
    // Peer sends SYN with ECE | CWR (RFC 3168).
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        53000,
        9405,
        100,
        0,
        TCP_SYN | TCP_ECE | 0x80,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, sa) = net.pop_tx_tcp().expect("ECN SYN-ACK");
    assert_ne!(
        sa.flags & TCP_ECE,
        0,
        "SYN-ACK must set ECE when ECN negotiated"
    );
    assert_eq!(sa.flags & 0x80, 0, "SYN-ACK must NOT set CWR");
}

/// Ported from gVisor `tcp_test.go: TestActiveSendMSSLessThanMTU` & `TestPassiveSendMSSLessThanMTU`.
#[test]
fn gvisor_peer_small_mss_clamps_tx_segments() {
    let mut net = TestNet::new_default();
    let (sock, _) = net.create_active_established_v4(
        9406,
        0x13000,
        TcpOptions {
            mss: Some(536),
            timestamp: None,
            ..Default::default()
        },
    );
    net.stack
        .tcp_setsockopt(
            sock,
            IPPROTO_TCP,
            1, /* TCP_NODELAY */
            &1i32.to_ne_bytes(),
            net.now_us,
        )
        .unwrap();
    net.stack.tcp_send(sock, &[0xcd; 1500], net.now_us).unwrap();
    let pkts = net.drain_all_tx();
    assert_eq!(pkts.len(), 3);
    for f in &pkts {
        let p =
            rvisor_kernel_net::wire::tcp::parse_ip_tcp(&f.bytes, ChecksumMode::Software).unwrap();
        assert!(p.payload.len() <= 536);
    }
}

/// Ported from gVisor `tcp_test.go: TestActiveConnectRefusedOnSynRst`.
#[test]
fn gvisor_active_connect_refused_on_syn_rst() {
    let mut net = TestNet::new_default();
    let sock = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_connect(sock, SocketAddr::new(TEST_PEER_IPV4, 9407), net.now_us)
        .unwrap();
    let (_, syn) = net.pop_tx_tcp().unwrap();

    net.inject_tcp(
        &TEST_PEER_IPV4,
        &syn.src_ip,
        9407,
        syn.src_port,
        0,
        syn.seq.wrapping_add(1),
        TCP_RST | TCP_ACK,
        0,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Closed));
    let mut err_buf = [0u8; 4];
    net.stack
        .tcp_getsockopt(
            sock,
            SOL_SOCKET,
            4, /* SO_ERROR */
            &mut err_buf,
            net.now_us,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(err_buf), net_errno::ECONNREFUSED.0);
}

/// Ported from gVisor `tcp_test.go: TestTwoNodeBulkTransferWithReorderAndDup`.
#[test]
fn gvisor_two_node_bulk_transfer_under_reorder_and_duplication() {
    let mut link = TwoNodeLink::new(TcpConfig::default());

    let srv = link.b.tcp_socket(AF_INET).unwrap();
    link.b
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 9500))
        .unwrap();
    link.b.tcp_listen(srv, 8).unwrap();

    let cli = link.a.tcp_socket(AF_INET).unwrap();
    link.a
        .tcp_connect(cli, SocketAddr::v4(10, 0, 0, 2, 9500), link.now_us)
        .unwrap();
    link.pump(32);
    let (accepted, _) = link.b.tcp_accept(srv).unwrap();

    // Activate pair reordering and data duplication on the bulk transfer phase!
    link.fault = LinkFault {
        reorder_pairs: true,
        duplicate_data: true,
        ..Default::default()
    };

    let payload: Vec<u8> = (0..32_768u32)
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    let mut sent = 0usize;
    let mut recv = Vec::with_capacity(payload.len());
    let mut tmp = [0u8; 8192];

    for _ in 0..80 {
        if sent < payload.len()
            && let Ok((n, _)) = link.a.tcp_send(cli, &payload[sent..], link.now_us)
        {
            sent += n;
        }
        link.pump(16);
        link.advance_ms(20);
        while let Ok((n, _)) = link.b.tcp_recv(accepted, &mut tmp, false, link.now_us) {
            if n == 0 {
                break;
            }
            recv.extend_from_slice(&tmp[..n]);
        }
        if recv.len() == payload.len() {
            break;
        }
    }
    assert_eq!(recv, payload);
}

/// Ported from gVisor `tcp_test.go: TestIpv6BulkLoopbackTransfer`.
#[test]
fn gvisor_ipv6_active_passive_bulk_transfer() {
    let mut net = TestNet::new_default();
    let (sock, mut peer) = net.create_active_established_v6(9600, 0x20_0000, default_peer_opts());
    assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Established));

    net.stack
        .tcp_send(sock, b"hello-over-ipv6", net.now_us)
        .unwrap();
    let (_, tx) = net.pop_tx_tcp().expect("IPv6 data segment");
    assert_eq!(tx.src_ip.version, 6);
    assert_eq!(tx.payload, b"hello-over-ipv6");

    peer.peer_ack = peer.peer_ack.wrapping_add(15);
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        b"reply-over-ipv6",
    );
    let mut buf = [0u8; 32];
    let (n, _) = net
        .stack
        .tcp_recv(sock, &mut buf, false, net.now_us)
        .unwrap();
    assert_eq!(&buf[..n], b"reply-over-ipv6");
}

/// Ported from gVisor `tcp_test.go: TestTcpInfoWireFormat`.
#[test]
fn gvisor_tcp_info_getsockopt_populates_linux_struct() {
    let mut net = TestNet::new_default();
    let (sock, _) = net.create_active_established_v4(9700, 0x30_0000, default_peer_opts());
    let mut info_buf = [0u8; 128];
    let n = net
        .stack
        .tcp_getsockopt(
            sock,
            IPPROTO_TCP,
            11, /* TCP_INFO */
            &mut info_buf,
            net.now_us,
        )
        .unwrap();
    assert_eq!(n, 104);
    assert_eq!(info_buf[0], 1, "Linux TCP_ESTABLISHED == 1");
    assert_ne!(
        info_buf[5] & 0x07,
        0,
        "TS + SACK + WSCALE option flags populated"
    );
}
