#![forbid(unsafe_code)]

//! Regressions for spurious retransmissions seen in `guest_tcp_3col` once `tx_queue` order was
//! fixed: repeated SACK retransmits of one hole, RACK losses from clocks read out of order by
//! concurrent callers, and window-update ACKs identical to the previous ACK (peer dupacks).
//! Also covers the recovery paths those fixes must not break: a tail loss on a partial ACK, SACK
//! holes after an RTO, RACK on partial ACKs, the RACK reorder timer, and go-back-N after an RTO.
//! And RACK's own rules: the loss test uses the latest RTT, not the minimum; the reorder timer
//! and the tail-loss probe are never armed together; a timestamp undo counts as reordering.

use rvisor_kernel_net::stack::{PeerConnState, TcpHeaderSnapshot, TestNet};
use rvisor_kernel_net::tcp::{TcpConfig, TcpSocketId, WARM_FLAG_REORDERED};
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
    peer_ack_sacks(net, peer, ack, sack.as_slice());
}

fn peer_ack_sacks(net: &mut TestNet, peer: &PeerConnState, ack: u32, sacks: &[(u32, u32)]) {
    let mut opts = TcpOptions::default();
    opts.sack_blocks[..sacks.len()].copy_from_slice(sacks);
    opts.sack_count = sacks.len() as u8;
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

fn seg_end(s: &TcpHeaderSnapshot) -> u32 {
    s.seq.wrapping_add(s.payload.len() as u32)
}

#[test]
fn partial_ack_resends_a_lost_tail_without_waiting_for_rto() {
    let (mut net, sock, peer) = established(TcpConfig::default(), Some(7));
    net.stack.tcp_send(sock, &[1; MSS], net.now_us).unwrap();
    let warm = data_segments(&mut net);
    net.advance_ms(2);
    peer_ack(&mut net, &peer, seg_end(&warm[0]), None);
    net.drain_all_tx();

    net.stack
        .tcp_send(sock, &[2; 10 * MSS], net.now_us)
        .unwrap();
    let sent = data_segments(&mut net);
    assert_eq!(sent.len(), 10);

    // Segments 0 and 9 are lost: 1..=8 arrive and are SACKed, then segment 0 is retransmitted.
    let mut rtx = 0;
    for seg in &sent[1..9] {
        peer_ack(
            &mut net,
            &peer,
            sent[0].seq,
            Some((sent[1].seq, seg_end(seg))),
        );
        rtx += data_segments(&mut net)
            .iter()
            .filter(|s| s.seq == sent[0].seq)
            .count();
    }
    assert_eq!(rtx, 1);

    // The retransmission of 0 arrives: a partial ACK up to the lost tail.
    peer_ack(&mut net, &peer, sent[9].seq, None);
    let out = data_segments(&mut net);
    assert!(
        out.iter().any(|s| s.seq == sent[9].seq),
        "the lost tail must go out on the partial ACK, not after an RTO"
    );
}

#[test]
fn sack_holes_below_an_old_high_rxt_are_resent_after_rto() {
    // RACK off: it would otherwise find hole 5 by time and mask a stale HighRxt.
    let (mut net, sock, peer) = established(
        TcpConfig {
            enable_rack: false,
            ..TcpConfig::default()
        },
        Some(7),
    );
    net.stack
        .tcp_send(sock, &[3; 10 * MSS], net.now_us)
        .unwrap();
    let sent = data_segments(&mut net);
    assert_eq!(sent.len(), 10);

    // Segments 0 and 5 are lost; fast recovery retransmits both, moving HighRxt past 5.
    let sacks = [
        (sent[1].seq, seg_end(&sent[4])),
        (sent[6].seq, seg_end(&sent[9])),
    ];
    for _ in 0..4 {
        peer_ack_sacks(&mut net, &peer, sent[0].seq, &sacks);
    }
    let first = data_segments(&mut net);
    assert!(first.iter().any(|s| s.seq == sent[5].seq));

    // Both retransmissions are lost too: the RTO resends segment 0.
    net.advance_ms(1_500);
    let rto = data_segments(&mut net);
    assert!(rto.iter().any(|s| s.seq == sent[0].seq));
    assert!(rto.iter().all(|s| s.seq != sent[5].seq));

    // The peer still reports the same SACK holes: segment 5 must be resent in Loss too.
    let mut resent = Vec::new();
    for _ in 0..4 {
        peer_ack_sacks(&mut net, &peer, sent[0].seq, &sacks);
        resent.extend(data_segments(&mut net).iter().map(|s| s.seq));
    }
    assert_eq!(
        resent,
        [sent[5].seq],
        "hole 5 must be resent once after the RTO, and segment 0 not again"
    );
}

/// One MSS sent and ACKed 2 ms later, so RACK's min RTT is 2 ms.
fn warm_up(net: &mut TestNet, sock: TcpSocketId, peer: &PeerConnState) {
    net.stack.tcp_send(sock, &[1; MSS], net.now_us).unwrap();
    let warm = data_segments(net);
    net.advance_ms(2);
    peer_ack(net, peer, seg_end(&warm[0]), None);
    net.drain_all_tx();
}

#[test]
fn rack_resends_a_lost_retransmission_on_a_partial_ack() {
    let (mut net, sock, peer) = established(TcpConfig::default(), Some(7));
    warm_up(&mut net, sock, &peer);
    net.stack
        .tcp_send(sock, &[4; 10 * MSS], net.now_us)
        .unwrap();
    let sent = data_segments(&mut net);
    assert_eq!(sent.len(), 10);

    // Holes at 0, 3 and 6: three duplicate ACKs retransmit each once.
    net.advance_ms(2);
    let sacks = [
        (sent[1].seq, seg_end(&sent[2])),
        (sent[4].seq, seg_end(&sent[5])),
        (sent[7].seq, seg_end(&sent[9])),
    ];
    let mut rtx = Vec::new();
    for _ in 0..3 {
        peer_ack_sacks(&mut net, &peer, sent[0].seq, &sacks);
        rtx.extend(data_segments(&mut net).iter().map(|s| s.seq));
        net.advance_us(100);
    }
    assert_eq!(rtx, [sent[0].seq, sent[3].seq, sent[6].seq]);

    // The retransmissions of 0 and 6 arrive, the one of 3 is lost. 3 is below HighRxt and has
    // fewer than DupThresh SACKed segments above it, so only RACK can see it is lost.
    net.advance_ms(2);
    peer_ack_sacks(
        &mut net,
        &peer,
        sent[3].seq,
        &[(sent[4].seq, seg_end(&sent[9]))],
    );
    let out = data_segments(&mut net);
    assert!(
        out.iter().any(|s| s.seq == sent[3].seq),
        "RACK must resend 3 on the partial ACK, not after an RTO"
    );
}

#[test]
fn rack_reorder_timer_resends_a_hole_inside_the_reorder_window() {
    let (mut net, sock, peer) = established(TcpConfig::default(), Some(7));
    warm_up(&mut net, sock, &peer);
    net.stack.tcp_send(sock, &[5; 2 * MSS], net.now_us).unwrap();
    let sent = data_segments(&mut net);
    assert_eq!(sent.len(), 2);

    // Segment 1 is SACKed one RTT later. 0 was sent with it, so it is still within the reorder
    // window: not lost yet, but RACK arms its reorder timer.
    net.advance_ms(2);
    peer_ack(
        &mut net,
        &peer,
        sent[0].seq,
        Some((sent[1].seq, seg_end(&sent[1]))),
    );
    assert!(data_segments(&mut net).is_empty());

    // The reorder window (min RTT / 4) is long past after 1 ms; the PTO is 10+ ms away.
    net.advance_ms(1);
    let out = data_segments(&mut net);
    assert!(
        out.iter().any(|s| s.seq == sent[0].seq),
        "the reorder timer must resend 0 without waiting for the TLP or the RTO"
    );
}

#[test]
fn go_back_n_after_rto_does_not_resend_a_hole_a_duplicate_ack_resent() {
    let (mut net, sock, peer) = established(TcpConfig::default(), Some(7));
    net.stack
        .tcp_send(sock, &[6; 10 * MSS], net.now_us)
        .unwrap();
    let sent = data_segments(&mut net);
    assert_eq!(sent.len(), 10);
    let sacks = [
        (sent[1].seq, seg_end(&sent[4])),
        (sent[6].seq, seg_end(&sent[9])),
    ];
    for _ in 0..4 {
        peer_ack_sacks(&mut net, &peer, sent[0].seq, &sacks);
    }
    data_segments(&mut net);

    // The fast-recovery retransmissions are lost; the RTO resends 0, a dupack in Loss resends 5.
    net.advance_ms(1_500);
    data_segments(&mut net);
    net.advance_ms(2);
    peer_ack_sacks(&mut net, &peer, sent[0].seq, &sacks);
    let loss = data_segments(&mut net);
    assert_eq!(
        loss.iter().map(|s| s.seq).collect::<Vec<_>>(),
        [sent[5].seq]
    );

    // The RTO copy of 0 arrives: the partial ACK must not send 5 a second time.
    net.advance_ms(2);
    peer_ack_sacks(&mut net, &peer, sent[5].seq, &sacks[1..]);
    let out = data_segments(&mut net);
    assert!(
        out.iter().all(|s| s.seq != sent[5].seq),
        "5 was already resent in this Loss episode"
    );
}

#[test]
fn rack_waits_out_the_reorder_window_when_the_rtt_is_above_its_minimum() {
    let (mut net, sock, peer) = established(TcpConfig::default(), Some(7));
    warm_up(&mut net, sock, &peer);
    net.stack.tcp_send(sock, &[7; MSS], net.now_us).unwrap();
    net.advance_us(100);
    net.stack.tcp_send(sock, &[8; MSS], net.now_us).unwrap();
    let sent = data_segments(&mut net);
    assert_eq!(sent.len(), 2);

    // The path slowed down: 1 is SACKed 8 ms after it was sent, against a 2 ms min RTT. 0 went
    // out 100 us before 1, inside the reorder window (min RTT / 4 = 500 us), so it is not lost
    // yet: RFC 8985 compares against RACK.rtt (8 ms), not the 2 ms minimum.
    net.advance_ms(8);
    peer_ack(
        &mut net,
        &peer,
        sent[0].seq,
        Some((sent[1].seq, seg_end(&sent[1]))),
    );
    assert!(
        data_segments(&mut net).is_empty(),
        "0 is still inside the reorder window"
    );

    net.advance_ms(1);
    let out = data_segments(&mut net);
    assert!(
        out.iter().any(|s| s.seq == sent[0].seq),
        "the reorder timer resends 0 once the window has passed"
    );
}

#[test]
fn reorder_timer_and_tail_loss_probe_never_fire_in_one_poll() {
    let (mut net, sock, peer) = established(TcpConfig::default(), Some(7));
    warm_up(&mut net, sock, &peer);
    net.stack.tcp_send(sock, &[5; 2 * MSS], net.now_us).unwrap();
    let sent = data_segments(&mut net);
    net.advance_ms(2);
    peer_ack(
        &mut net,
        &peer,
        sent[0].seq,
        Some((sent[1].seq, seg_end(&sent[1]))),
    );
    data_segments(&mut net);

    // Past both the reorder deadline and the PTO the send armed, still short of the RTO: only
    // the reorder timer may act (RFC 8985 §7.2: no PTO once data is SACKed, §8: one timer).
    net.advance_ms(50);
    let out: Vec<u32> = data_segments(&mut net).iter().map(|s| s.seq).collect();
    assert_eq!(out, [sent[0].seq], "one resend of 0 and no probe of 1");
}

fn ts_ack(
    net: &mut TestNet,
    peer: &PeerConnState,
    ack: u32,
    tsval: u32,
    tsecr: u32,
    sack: &[(u32, u32)],
) {
    let mut opts = TcpOptions {
        timestamp: Some((tsval, tsecr)),
        ..Default::default()
    };
    opts.sack_blocks[..sack.len()].copy_from_slice(sack);
    opts.sack_count = sack.len() as u8;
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
fn timestamp_undo_of_a_spurious_recovery_records_reordering() {
    let mut net = TestNet::with_config(TcpConfig {
        enable_delayed_ack: false,
        ..TcpConfig::default()
    });
    let opts = TcpOptions {
        mss: Some(MSS as u16),
        window_scale: Some(7),
        sack_permitted: true,
        timestamp: Some((1_000, 0)),
        ..Default::default()
    };
    let (sock, peer) = net.create_active_established_v4(9000, 0x1000_0000, opts);
    net.stack
        .tcp_send(sock, &[9; 10 * MSS], net.now_us)
        .unwrap();
    let sent = data_segments(&mut net);
    assert_eq!(sent.len(), 10);
    let tsval0 = sent[0].options.timestamp.unwrap().0;

    // 0 is only late: three SACKed dupacks put the sender in recovery and it resends 0.
    net.advance_ms(2);
    for (i, seg) in sent[1..4].iter().enumerate() {
        ts_ack(
            &mut net,
            &peer,
            sent[0].seq,
            1_001 + i as u32,
            tsval0,
            &[(sent[1].seq, seg_end(seg))],
        );
    }
    assert!(data_segments(&mut net).iter().any(|s| s.seq == sent[0].seq));

    // The original 0 arrives: its echoed timestamp predates the recovery, so it was spurious.
    ts_ack(&mut net, &peer, seg_end(&sent[9]), 1_010, tsval0, &[]);
    let warm = net.stack.tcp_engine().warm_row(sock).unwrap();
    assert_ne!(
        warm.warm_flags & WARM_FLAG_REORDERED,
        0,
        "an undone recovery must widen RACK's reorder window next time"
    );
}
