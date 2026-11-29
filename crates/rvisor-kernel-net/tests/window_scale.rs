#![forbid(unsafe_code)]

//! RFC 7323 receive window scaling with receive-buffer autotuning: the shift is fixed in the
//! SYN, so it has to cover the largest buffer autotuning can grow to, or the advertised window
//! stays capped at `65535 << shift` however large the buffer gets.

use rvisor_kernel_net::stack::{PeerConnState, TestNet};
use rvisor_kernel_net::tcp::{TcpConfig, TcpSocketId, TcpShard};
use rvisor_kernel_net::wire::nic::ChecksumMode;
use rvisor_kernel_net::wire::tcp::{TCP_ACK, TcpOptions, parse_ip_tcp};

const MSS: usize = 1460;

fn peer_opts() -> TcpOptions {
    TcpOptions {
        mss: Some(MSS as u16),
        window_scale: Some(7),
        sack_permitted: true,
        ..Default::default()
    }
}

#[test]
fn syn_window_scale_covers_the_autotuning_maximum() {
    let cfg = TcpConfig::default();
    let want = TcpShard::calc_window_scale(cfg.max_rcvbuf);
    assert_eq!(want, 7);

    let mut net = TestNet::with_config(cfg);
    let (_, active) = net.create_active_established_v4(9000, 0x1000_0000, peer_opts());
    assert_eq!(active.local_wscale, Some(want), "SYN");
    let (_, _, passive) = net.create_passive_established_v4(8080, 40000, 0x2000_0000, peer_opts());
    assert_eq!(passive.local_wscale, Some(want), "SYN-ACK");

    // Without autotuning the buffer cannot grow, so the shift is sized for the buffer itself.
    let mut fixed = TestNet::with_config(TcpConfig {
        enable_rcv_autotuning: false,
        ..cfg
    });
    let (_, peer) = fixed.create_active_established_v4(9000, 0x1000_0000, peer_opts());
    assert_eq!(
        peer.local_wscale,
        Some(TcpShard::calc_window_scale(cfg.default_rcvbuf))
    );
}

/// Right edge of the window advertised by the last ACK in `frames`, and the window in bytes.
fn last_advert(net: &mut TestNet, shift: u8) -> Option<(u32, u32)> {
    net.drain_all_tx()
        .iter()
        .filter_map(|f| parse_ip_tcp(&f.bytes, ChecksumMode::Software))
        .filter(|s| s.flags & TCP_ACK != 0)
        .map(|s| {
            let wnd = (s.window as u32) << shift;
            (s.ack.wrapping_add(wnd), wnd)
        })
        .last()
}

fn fill_window(net: &mut TestNet, peer: &PeerConnState, seq: &mut u32, edge: u32) {
    while (edge.wrapping_sub(*seq) as i32) >= MSS as i32 {
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            *seq,
            peer.peer_ack,
            TCP_ACK,
            u16::MAX,
            &TcpOptions::default(),
            &[9; MSS],
        );
        *seq = seq.wrapping_add(MSS as u32);
    }
}

fn read_all(net: &mut TestNet, sock: TcpSocketId, buf: &mut [u8]) -> usize {
    let mut total = 0;
    while let Ok((n, _)) = net.stack.tcp_recv(sock, buf, false, net.now_us) {
        if n == 0 {
            break;
        }
        total += n;
    }
    total
}

#[test]
fn advertised_window_follows_autotuning_past_the_initial_buffer() {
    let cfg = TcpConfig {
        enable_timestamps: false,
        enable_delayed_ack: false,
        ..TcpConfig::default()
    };
    let mut net = TestNet::with_config(cfg);
    let (sock, peer) = net.create_active_established_v4(9000, 0x1000_0000, peer_opts());
    let shift = peer.local_wscale.unwrap_or(0);
    let mut seq = peer.peer_seq;
    let mut edge = seq.wrapping_add(cfg.default_rcvbuf.min(u16::MAX as u32));
    let mut buf = vec![0u8; 1 << 20];
    let mut max_wnd = 0u32;

    // A bulk sender that always fills the window, and an application that reads everything
    // once per 20 ms round, longer than the stack's RTT floor for autotuning.
    for _ in 0..8 {
        fill_window(&mut net, &peer, &mut seq, edge);
        if let Some((e, _)) = last_advert(&mut net, shift) {
            edge = e;
        }
        read_all(&mut net, sock, &mut buf);
        if let Some((e, w)) = last_advert(&mut net, shift) {
            edge = e;
            max_wnd = max_wnd.max(w);
        }
        net.advance_ms(20);
    }

    assert!(
        max_wnd > 2 * cfg.default_rcvbuf,
        "the advertised window must grow with the autotuned buffer, peaked at {max_wnd} B"
    );
}
