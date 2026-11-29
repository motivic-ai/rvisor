#![forbid(unsafe_code)]

//! Regressions for spurious retransmissions seen in `guest_tcp_3col` once `tx_queue` order was
//! fixed: repeated SACK retransmits of one hole, RACK losses from clocks read out of order by
//! concurrent callers, and window-update ACKs identical to the previous ACK (peer dupacks).

use rvisor_kernel_net::stack::{PeerConnState, TcpHeaderSnapshot, TestNet};
use rvisor_kernel_net::tcp::{TcpConfig, TcpSocketId};
use rvisor_kernel_net::wire::nic::ChecksumMode;
use rvisor_kernel_net::wire::tcp::{TCP_ACK, TcpOptions, parse_ip_tcp};

const MSS: usize = 1460;

fn established(
    config: TcpConfig,
    window_scale: Option<u8>,
) -> (TestNet, TcpSocketId, PeerConnState) {
    let mut net = TestNet::with_config(TcpConfig {
        enable_timestamps: false,
        enable_delayed_ack: false,
        ..config
    });
    let opts = TcpOptions {
        mss: Some(MSS as u16),
        window_scale,
        sack_permitted: true,
        ..Default::default()
    };
    let (sock, peer) = net.create_active_established_v4(9000, 0x1000_0000, opts);
    (net, sock, peer)
}

fn data_segments(net: &mut TestNet) -> Vec<TcpHeaderSnapshot> {
    net.drain_all_tx()
        .iter()
        .filter_map(|f| parse_ip_tcp(&f.bytes, ChecksumMode::Software))
        .map(|p| TcpHeaderSnapshot::from_parsed(&p))
        .filter(|s| !s.payload.is_empty())
        .collect()
}

fn peer_ack(net: &mut TestNet, peer: &PeerConnState, ack: u32, sack: Option<(u32, u32)>) {
    let mut opts = TcpOptions::default();
    if let Some(block) = sack {
        opts.sack_blocks[0] = block;
        opts.sack_count = 1;
    }
    net.inject_tcp(
        &peer.peer_ip,
        &peer.local_ip,
        peer.peer_port,
        peer.local_port,
        peer.peer_seq,
        ack,
        TCP_ACK,
        u16::MAX,
        &opts,
        &[],
    );
}

#[test]
fn sack_recovery_retransmits_a_single_hole_once() {
    let (mut net, sock, peer) = established(TcpConfig::default(), Some(7));
    net.stack
        .tcp_send(sock, &[0x5A; 10 * MSS], net.now_us)
        .unwrap();
    let sent = data_segments(&mut net);
    assert_eq!(sent.len(), 10);
    let hole = sent[0].seq;

    // Segment 0 is lost; every later one arrives and is SACKed with a duplicate ACK.
    let mut retransmits = 0;
    for seg in &sent[1..] {
        let sack_end = seg.seq.wrapping_add(seg.payload.len() as u32);
        peer_ack(&mut net, &peer, hole, Some((sent[1].seq, sack_end)));
        retransmits += data_segments(&mut net)
            .iter()
            .filter(|s| s.seq == hole)
            .count();
    }
    assert_eq!(
        retransmits, 1,
        "the hole must be retransmitted exactly once"
    );
}

#[test]
fn rack_ignores_send_timestamps_read_out_of_order() {
    let (mut net, sock, peer) = established(TcpConfig::default(), Some(7));
    let t = net.now_us;
    // Two callers read the clock, the later reader takes the shard lock first.
    net.stack.tcp_send(sock, &[1; MSS], t + 10_000).unwrap();
    net.stack.tcp_send(sock, &[2; MSS], t).unwrap();
    let sent = data_segments(&mut net);
    assert_eq!(sent.len(), 2);
    let second = sent[1].seq;

    net.now_us = t + 10_100;
    peer_ack(&mut net, &peer, second, None);
    net.now_us = t + 10_200;
    peer_ack(&mut net, &peer, second, None);

    let rtx = data_segments(&mut net);
    assert!(
        rtx.iter().all(|s| s.seq != second),
        "one duplicate ACK must not make RACK declare the in-flight segment lost"
    );
}

#[test]
fn recv_does_not_repeat_an_identical_window_update() {
    // Without window scaling the 256 KiB receive buffer is advertised as the clamped 65535.
    let (mut net, sock, peer) = established(
        TcpConfig {
            enable_window_scaling: false,
            ..TcpConfig::default()
        },
        None,
    );
    let mut seq = peer.peer_seq;
    for _ in 0..100 {
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            seq,
            peer.peer_ack,
            TCP_ACK,
            u16::MAX,
            &TcpOptions::default(),
            &[7; MSS],
        );
        seq = seq.wrapping_add(MSS as u32);
    }
    net.drain_all_tx();

    let mut buf = vec![0u8; 256 << 10];
    let (n, _) = net
        .stack
        .tcp_recv(sock, &mut buf, false, net.now_us)
        .unwrap();
    assert_eq!(n, 100 * MSS);
    let frames = net.drain_all_tx();
    assert!(
        frames.is_empty(),
        "window stayed at the clamped 65535: an update ACK would be a duplicate ACK"
    );
}
