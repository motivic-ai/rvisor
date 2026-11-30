#![forbid(unsafe_code)]

//! Send- and receive-buffer autotuning, and the locks `SO_SNDBUF` / `SO_RCVBUF` put on it
//! (Linux `tcp_sndbuf_expand`, `tcp_rcv_space_adjust`, `SOCK_SNDBUF_LOCK` / `SOCK_RCVBUF_LOCK`).

use rvisor_kernel_net::abi::{AF_INET, SOL_SOCKET};
use rvisor_kernel_net::stack::{NetStack, TEST_PEER_IPV4, TestNet, TwoNodeLink};
use rvisor_kernel_net::tcp::{SocketAddr, TcpConfig, TcpShard, TcpSocketId};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::ChecksumMode;
use rvisor_kernel_net::wire::tcp::{TCP_ACK, TCP_SYN, TcpOptions, parse_ip_tcp};

const SO_SNDBUF: i32 = 7;
const SO_RCVBUF: i32 = 8;
const MSS: usize = 1460;

fn sockopt(stack: &NetStack, sock: TcpSocketId, name: i32) -> u32 {
    let mut out = [0u8; 4];
    stack
        .tcp_getsockopt(sock, SOL_SOCKET, name, &mut out, 0)
        .unwrap();
    u32::from_ne_bytes(out)
}

fn set_sockopt(stack: &NetStack, sock: TcpSocketId, name: i32, val: i32) {
    stack
        .tcp_setsockopt(sock, SOL_SOCKET, name, &val.to_ne_bytes(), 0)
        .unwrap();
}

/// A connection from `link.a` to a listener on `link.b`, with `before_connect` applied to the
/// client socket first. Returns `(client, accepted)`.
fn connect(
    link: &mut TwoNodeLink,
    port: u16,
    before_connect: impl FnOnce(&NetStack, TcpSocketId),
) -> (TcpSocketId, TcpSocketId) {
    let srv = link.b.tcp_socket(AF_INET).unwrap();
    link.b
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::UNSPEC_V4, port))
        .unwrap();
    link.b.tcp_listen(srv, 8).unwrap();
    let cli = link.a.tcp_socket(AF_INET).unwrap();
    before_connect(&link.a, cli);
    link.a
        .tcp_connect(cli, SocketAddr::v4(10, 0, 0, 2, port), link.now_us)
        .unwrap();
    link.pump(32);
    let (accepted, _) = link.b.tcp_accept(srv).unwrap();
    (cli, accepted)
}

/// An application that writes until the send buffer is full and a reader that keeps up.
fn bulk(link: &mut TwoNodeLink, cli: TcpSocketId, srv: TcpSocketId, total: usize) {
    let chunk = vec![0x5Au8; 64 * 1024];
    let mut rbuf = vec![0u8; 1 << 20];
    let (mut sent, mut received) = (0, 0);
    while received < total {
        while sent < total {
            match link.a.tcp_send(cli, &chunk, link.now_us) {
                Ok((n, _)) if n > 0 => sent += n,
                _ => break,
            }
        }
        link.pump(64);
        while let Ok((n, _)) = link.b.tcp_recv(srv, &mut rbuf, false, link.now_us) {
            if n == 0 {
                break;
            }
            received += n;
        }
        link.advance_ms(1);
    }
}

#[test]
fn send_buffer_grows_under_a_sustained_transfer_and_not_when_idle() {
    let cfg = TcpConfig::default();
    let mut link = TwoNodeLink::new(cfg);
    let (cli, srv) = connect(&mut link, 7100, |_, _| {});
    let (idle, _) = connect(&mut link, 7101, |_, _| {});
    let (chatty, chatty_srv) = connect(&mut link, 7102, |_, _| {});
    assert_eq!(sockopt(&link.a, cli, SO_SNDBUF), cfg.default_sndbuf);

    bulk(&mut link, cli, srv, 16 << 20);
    let grown = sockopt(&link.a, cli, SO_SNDBUF);
    assert!(
        grown > cfg.default_sndbuf && grown <= cfg.max_sndbuf,
        "a writer held back by the send buffer must get a larger one, got {grown} B"
    );

    // Small request/response traffic never fills the buffer, so it never grows either.
    let mut rbuf = [0u8; 256];
    for _ in 0..200 {
        link.a.tcp_send(chatty, &[1u8; 100], link.now_us).unwrap();
        link.pump(16);
        let _ = link.b.tcp_recv(chatty_srv, &mut rbuf, false, link.now_us);
        link.advance_ms(1);
    }
    link.advance_ms(10_000);
    link.pump(16);
    assert_eq!(sockopt(&link.a, idle, SO_SNDBUF), cfg.default_sndbuf);
    assert_eq!(sockopt(&link.a, chatty, SO_SNDBUF), cfg.default_sndbuf);
    assert_eq!(
        sockopt(&link.a, cli, SO_SNDBUF),
        grown,
        "idle after the transfer"
    );
}

#[test]
fn so_sndbuf_locks_the_send_buffer() {
    let mut link = TwoNodeLink::new(TcpConfig::default());
    let (cli, srv) = connect(&mut link, 7200, |stack, sock| {
        set_sockopt(stack, sock, SO_SNDBUF, 64 * 1024)
    });
    assert_eq!(
        sockopt(&link.a, cli, SO_SNDBUF),
        128 * 1024,
        "Linux doubles the value"
    );
    bulk(&mut link, cli, srv, 16 << 20);
    assert_eq!(sockopt(&link.a, cli, SO_SNDBUF), 128 * 1024);

    // Set on a connected socket, it locks from then on.
    let (cli, srv) = connect(&mut link, 7201, |_, _| {});
    set_sockopt(&link.a, cli, SO_SNDBUF, 96 * 1024);
    bulk(&mut link, cli, srv, 16 << 20);
    assert_eq!(sockopt(&link.a, cli, SO_SNDBUF), 192 * 1024);
}

#[test]
fn so_rcvbuf_locks_the_receive_buffer_and_sizes_the_window_scale() {
    let cfg = TcpConfig {
        enable_timestamps: false,
        enable_delayed_ack: false,
        ..TcpConfig::default()
    };
    let mut net = TestNet::with_config(cfg);
    let listener = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(listener, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 8080))
        .unwrap();
    set_sockopt(&net.stack, listener, SO_RCVBUF, 64 * 1024);
    net.stack.tcp_listen(listener, 4).unwrap();
    let rcvbuf = 128 * 1024u32;

    let local_ip = net.local_v4();
    let syn_opts = TcpOptions {
        mss: Some(MSS as u16),
        window_scale: Some(7),
        sack_permitted: true,
        ..Default::default()
    };
    let peer_iss = 0x4000_0000u32;
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        41_000,
        8080,
        peer_iss,
        0,
        TCP_SYN,
        u16::MAX,
        &syn_opts,
        &[],
    );
    let (_, syn_ack) = net.pop_tx_tcp().expect("SYN-ACK");
    let shift = syn_ack.options.window_scale.expect("window scale");
    assert_eq!(
        shift,
        TcpShard::calc_window_scale(rcvbuf),
        "the shift is sized for the SO_RCVBUF buffer, not for autotuning's maximum"
    );
    let mut seq = peer_iss.wrapping_add(1);
    let ack = syn_ack.seq.wrapping_add(1);
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        41_000,
        8080,
        seq,
        ack,
        TCP_ACK,
        u16::MAX,
        &TcpOptions::default(),
        &[],
    );
    let (child, _) = net.stack.tcp_accept(listener).expect("accepted");
    assert_eq!(sockopt(&net.stack, child, SO_RCVBUF), rcvbuf);

    // A bulk sender that always fills the window and an application that reads everything
    // once per 20 ms round: enough for autotuning to grow an unlocked buffer (window_scale.rs).
    let mut edge = seq.wrapping_add(syn_ack.window as u32);
    let mut buf = vec![0u8; 1 << 20];
    let mut max_wnd = 0u32;
    for _ in 0..8 {
        while (edge.wrapping_sub(seq) as i32) >= MSS as i32 {
            net.inject_tcp(
                &TEST_PEER_IPV4,
                &local_ip,
                41_000,
                8080,
                seq,
                ack,
                TCP_ACK,
                u16::MAX,
                &TcpOptions::default(),
                &[9; MSS],
            );
            seq = seq.wrapping_add(MSS as u32);
        }
        while let Ok((n, _)) = net.stack.tcp_recv(child, &mut buf, false, net.now_us) {
            if n == 0 {
                break;
            }
        }
        for s in net
            .drain_all_tx()
            .iter()
            .filter_map(|f| parse_ip_tcp(&f.bytes, ChecksumMode::Software))
        {
            let wnd = (s.window as u32) << shift;
            edge = s.ack.wrapping_add(wnd);
            max_wnd = max_wnd.max(wnd);
        }
        net.advance_ms(20);
    }
    assert!(max_wnd > 0);
    assert!(
        max_wnd <= rcvbuf,
        "a buffer sized with SO_RCVBUF must not autotune, window peaked at {max_wnd} B"
    );
    assert_eq!(sockopt(&net.stack, child, SO_RCVBUF), rcvbuf);
}

#[test]
fn low_bdp_link_does_not_over_expand_send_buffer() {
    let cfg = TcpConfig::default();
    let mut link = TwoNodeLink::new(cfg);
    // Give the listener a large receive window (2 MiB, 4 MiB after Linux doubling) so rwnd is not
    // the bottleneck; only the measured BDP on a sub-millisecond low-BDP link bounds expansion.
    let srv_listener = link.b.tcp_socket(AF_INET).unwrap();
    link.b
        .tcp_bind(srv_listener, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 7300))
        .unwrap();
    set_sockopt(&link.b, srv_listener, SO_RCVBUF, 2 << 20);
    link.b.tcp_listen(srv_listener, 8).unwrap();

    let cli = link.a.tcp_socket(AF_INET).unwrap();
    link.a
        .tcp_connect(cli, SocketAddr::v4(10, 0, 0, 2, 7300), link.now_us)
        .unwrap();
    // Deliver SYN -> B, advance 200 us, deliver SYN-ACK -> A so rack_min_rtt_us is 200 us (a local
    // switch / loopback hop rather than a WAN link).
    let mut syn_tx = rvisor_kernel_net::wire::nic::VecTxSink::new();
    let _ = link.a.drain_tx_batch(&mut syn_tx, link.now_us);
    for f in &syn_tx.frames {
        let _ = link.b.process_rx_batch(&[(f.meta, &f.bytes)], link.now_us);
    }
    link.now_us += 200;
    let mut synack_tx = rvisor_kernel_net::wire::nic::VecTxSink::new();
    let _ = link.b.drain_tx_batch(&mut synack_tx, link.now_us);
    for f in &synack_tx.frames {
        let _ = link.a.process_rx_batch(&[(f.meta, &f.bytes)], link.now_us);
    }
    link.pump(8);
    let (srv, _) = link.b.tcp_accept(srv_listener).unwrap();

    // Transfer 4 MiB over a paced 1 Gbps link (64 KiB per 500 us tick, 200 us RTT -> ~25 KiB BDP,
    // well below the 256 KiB default send buffer) while keeping tx_buf full so tcp_sndbuf_expand runs.
    let total = 4 << 20;
    let chunk = vec![0x3Cu8; 64 * 1024];
    let mut rbuf = vec![0u8; 64 * 1024];
    let mut wire_a_to_b = std::collections::VecDeque::new();
    let (mut sent, mut received) = (0usize, 0usize);
    while received < total {
        while sent < total {
            match link.a.tcp_send(cli, &chunk, link.now_us) {
                Ok((n, _)) if n > 0 => sent += n,
                _ => break,
            }
        }
        let mut a_tx = rvisor_kernel_net::wire::nic::VecTxSink::new();
        let _ = link.a.drain_tx_batch(&mut a_tx, link.now_us);
        wire_a_to_b.extend(a_tx.frames);
        // Deliver up to 64 KiB per 500 us tick (~1 Gbps bottleneck).
        let mut budget = 64 * 1024usize;
        while budget > 0 {
            let Some(f) = wire_a_to_b.pop_front() else {
                break;
            };
            budget = budget.saturating_sub(f.bytes.len());
            let _ = link.b.process_rx_batch(&[(f.meta, &f.bytes)], link.now_us);
        }
        link.now_us += 500;
        let mut b_tx = rvisor_kernel_net::wire::nic::VecTxSink::new();
        let _ = link.b.drain_tx_batch(&mut b_tx, link.now_us);
        for f in &b_tx.frames {
            let _ = link.a.process_rx_batch(&[(f.meta, &f.bytes)], link.now_us);
        }
        while let Ok((n, _)) = link.b.tcp_recv(srv, &mut rbuf, false, link.now_us) {
            if n == 0 {
                break;
            }
            received += n;
        }
    }

    assert_eq!(
        sockopt(&link.a, cli, SO_SNDBUF),
        cfg.default_sndbuf,
        "a sub-millisecond low-BDP link must not over-expand SO_SNDBUF past its default"
    );
}

#[test]
fn cwnd_does_not_inflate_past_peer_max_window() {
    const IPPROTO_TCP: i32 = 6;
    const TCP_INFO: i32 = 11;

    let cfg = TcpConfig::default();
    let mut link = TwoNodeLink::new(cfg);
    let srv_listener = link.b.tcp_socket(AF_INET).unwrap();
    link.b
        .tcp_bind(srv_listener, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 7301))
        .unwrap();
    // Lock peer receive buffer to 64 KiB (128 KiB after Linux doubling).
    set_sockopt(&link.b, srv_listener, SO_RCVBUF, 64 * 1024);
    link.b.tcp_listen(srv_listener, 8).unwrap();

    let cli = link.a.tcp_socket(AF_INET).unwrap();
    link.a
        .tcp_connect(cli, SocketAddr::v4(10, 0, 0, 2, 7301), link.now_us)
        .unwrap();
    link.pump(32);
    let (srv, _) = link.b.tcp_accept(srv_listener).unwrap();

    bulk(&mut link, cli, srv, 2 << 20);
    let mut raw = [0u8; 104];
    link.a
        .tcp_getsockopt(cli, IPPROTO_TCP, TCP_INFO, &mut raw, link.now_us)
        .expect("TCP_INFO");
    let snd_mss = u32::from_le_bytes(raw[16..20].try_into().unwrap()).max(1);
    let snd_cwnd = u32::from_le_bytes(raw[80..84].try_into().unwrap());
    let peer_cap = 128 * 1024u32;
    let cwnd_bytes = snd_cwnd * snd_mss;
    assert!(
        cwnd_bytes <= peer_cap + 2 * snd_mss,
        "cwnd must stay bounded by peer's max_snd_wnd ({peer_cap} B), got {cwnd_bytes} B"
    );
}
