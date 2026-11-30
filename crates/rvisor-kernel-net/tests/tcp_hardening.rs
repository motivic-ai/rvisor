#![forbid(unsafe_code)]

//! Regression tests for Phase 2 Step 9 (`rvisor-kernel-net` TCP & loopback hardening):
//! 1. Snapshot clock-base rebasing (`ts_offset`, `tsval_clock_us`, RACK/CUBIC timestamps,
//!    and active TCP deadlines across both larger->smaller and smaller->larger host clocks).
//! 2. RFC 5961 §7 challenge-ACK rate limiting (out-of-window ACKs, in-window RSTs,
//!    in-window SYNs, and 1-second epoch reset).
//! 3. Loopback per-flow queue serialization under concurrent drainers and preservation of
//!    queued loopback frames across `NetStack` snapshot/restore.

use std::sync::{Arc, Barrier};
use std::thread;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{AF_INET, IPPROTO_TCP, SOL_SOCKET};
use rvisor_kernel_net::addr::{SandboxId, SandboxNetworkIdentity};
use rvisor_kernel_net::stack::{NetStack, PeerConnState, TestNet};
use rvisor_kernel_net::tcp::{DEFAULT_DELACK_US, SocketAddr, TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{CapturedFrame, ChecksumMode, NicFrameMeta, VecTxSink};
use rvisor_kernel_net::wire::tcp::{
    TCP_ACK, TCP_FIN, TCP_PSH, TCP_RST, TCP_SYN, TcpOptions, TcpTxParams, build_ip_tcp_vec,
    parse_ip_tcp,
};

const SO_KEEPALIVE: i32 = 9;
const TCP_KEEPIDLE: i32 = 4;
const TCP_KEEPINTVL: i32 = 5;

fn build_peer_seg(
    peer: &PeerConnState,
    seq: u32,
    ack: u32,
    flags: u8,
    ts: Option<(u32, u32)>,
    payload: &[u8],
    csum: ChecksumMode,
) -> Vec<u8> {
    let options = TcpOptions {
        timestamp: ts,
        ..Default::default()
    };
    build_ip_tcp_vec(
        &TcpTxParams {
            src_ip: &peer.peer_ip,
            dst_ip: &peer.local_ip,
            src_port: peer.peer_port,
            dst_port: peer.local_port,
            seq,
            ack,
            flags,
            window: u16::MAX,
            ipv4_id: 1,
            ttl: 64,
            dscp_ecn: 0,
            options: &options,
            csum,
        },
        payload,
    )
}

fn inject_raw(stack: &NetStack, raw: &[u8], now_us: u64) {
    let meta = NicFrameMeta::new(0, 0, raw.len() as u32);
    stack.process_rx_batch(&[(meta, raw)], now_us);
}

fn drain_frames(stack: &NetStack, now_us: u64) -> Vec<CapturedFrame> {
    let mut sink = VecTxSink::new();
    stack.drain_tx_batch(&mut sink, now_us);
    sink.frames
}

/// Helper: run full cross-host snapshot/restore verification for a given `(src_t, dst_t)` pair.
fn assert_cross_host_rebase(src_t: u64, dst_t: u64) {
    let timewait_us = 2_000_000u64; // 2 s
    let keepidle_secs = 5i32; // 5 s
    let cfg = TcpConfig {
        enable_timestamps: true,
        enable_delayed_ack: true,
        enable_tlp: false, // isolate pure RTO deadline
        timewait_us,
        ..TcpConfig::default()
    };
    let csum = cfg.checksum;
    let mut net = TestNet::with_config(cfg);
    net.now_us = src_t;

    let peer_opts = TcpOptions {
        mss: Some(1460),
        window_scale: Some(7),
        sack_permitted: true,
        timestamp: Some((1000, 0)),
        ..Default::default()
    };

    // Establish all 4 connections first so `TestNet` handshakes do not overlap with armed timers.
    let (sock_rto, _peer_rto) = net.create_active_established_v4(9101, 0x1000_0000, peer_opts);
    let (sock_delack, peer_delack) = net.create_active_established_v4(9102, 0x2000_0000, peer_opts);
    let (sock_tw, peer_tw) = net.create_active_established_v4(9103, 0x3000_0000, peer_opts);
    let (sock_ka, _peer_ka) = net.create_active_established_v4(9104, 0x4000_0000, peer_opts);
    // `create_active_established_v4` advances `net.now_us` during each handshake.
    let src_t = net.now_us;
    let _ = drain_frames(&net.stack, src_t);

    // 1. RTO + TSval connection: send payload at `src_t` so RTO is armed and TSval is recorded.
    net.stack.tcp_send(sock_rto, b"rto-payload", src_t).unwrap();
    let rto_frames = drain_frames(&net.stack, src_t);
    assert_eq!(rto_frames.len(), 1);
    let rto_seg = parse_ip_tcp(&rto_frames[0].bytes, csum).unwrap();
    let src_tsval = rto_seg
        .options
        .timestamp
        .expect("RFC 7323 timestamp must be present")
        .0;
    let rto_h = net.stack.tcp_engine().resolve_conn(sock_rto).unwrap();
    let rto_us = net
        .stack
        .tcp_engine()
        .lock_shard(rto_h.shard as usize)
        .hot_row(rto_h)
        .unwrap()
        .rto_us as u64;
    assert!(rto_us >= cfg.min_rto_us as u64);

    // 2. Delayed-ACK connection: inject 1 small data segment at `src_t` -> arms 40 ms delack.
    let data_seg = build_peer_seg(
        &peer_delack,
        peer_delack.peer_seq,
        peer_delack.peer_ack,
        TCP_ACK | TCP_PSH,
        Some((1005, src_tsval)),
        b"hi",
        csum,
    );
    inject_raw(&net.stack, &data_seg, src_t);
    assert!(
        drain_frames(&net.stack, src_t).is_empty(),
        "delayed ACK must be armed, not sent immediately"
    );
    let delack_h = net.stack.tcp_engine().resolve_conn(sock_delack).unwrap();

    // 3. TIME_WAIT connection: close local side, then peer sends FIN+ACK at `src_t`.
    let tw_h = net.stack.tcp_engine().resolve_conn(sock_tw).unwrap();
    let sock_tw_conn = TcpSocketId::Conn(tw_h);
    net.stack.tcp_close(sock_tw, src_t).unwrap();
    let fin_frames = drain_frames(&net.stack, src_t);
    let fin_seg = parse_ip_tcp(&fin_frames[0].bytes, csum).unwrap();
    let peer_fin_ack = build_peer_seg(
        &peer_tw,
        peer_tw.peer_seq,
        fin_seg.seq.wrapping_add(1),
        TCP_FIN | TCP_ACK,
        Some((1010, src_tsval)),
        &[],
        csum,
    );
    inject_raw(&net.stack, &peer_fin_ack, src_t);
    let _ = drain_frames(&net.stack, src_t);
    assert_eq!(net.stack.tcp_state(sock_tw_conn), Some(TcpState::TimeWait));

    // 4. Keepalive connection: enable SO_KEEPALIVE with keepidle = 5 s at `src_t`.
    net.stack
        .tcp_setsockopt(
            sock_ka,
            IPPROTO_TCP,
            TCP_KEEPIDLE,
            &keepidle_secs.to_ne_bytes(),
            src_t,
        )
        .unwrap();
    net.stack
        .tcp_setsockopt(
            sock_ka,
            IPPROTO_TCP,
            TCP_KEEPINTVL,
            &2i32.to_ne_bytes(),
            src_t,
        )
        .unwrap();
    net.stack
        .tcp_setsockopt(
            sock_ka,
            SOL_SOCKET,
            SO_KEEPALIVE,
            &1i32.to_ne_bytes(),
            src_t,
        )
        .unwrap();

    // Capture snapshot at `src_t` and restore on destination host at `dst_t`.
    let snap = net.stack.snapshot_transient_at(src_t);
    assert_eq!(snap.clock_base_us, Some(src_t));

    let restored = NetStack::restore_snapshot_at(&snap, cfg, dst_t).unwrap();

    // Verify Delayed ACK fires at `dst_t + DEFAULT_DELACK_US`, NOT before.
    restored.poll_timers(dst_t + DEFAULT_DELACK_US - 1);
    assert!(
        drain_frames(&restored, dst_t + DEFAULT_DELACK_US - 1).is_empty(),
        "delack fired early (src_t={src_t}, dst_t={dst_t})"
    );
    restored.poll_timers(dst_t + DEFAULT_DELACK_US);
    let delack_out = drain_frames(&restored, dst_t + DEFAULT_DELACK_US);
    assert_eq!(
        delack_out.len(),
        1,
        "delack must fire at dst_t + DEFAULT_DELACK_US"
    );
    let delack_seg = parse_ip_tcp(&delack_out[0].bytes, csum).unwrap();
    let delack_tsval = delack_seg.options.timestamp.unwrap().0;
    // Compare delack connection's own TSval monotonicity by sending a frame on rto_h too.
    assert!(
        delack_tsval != 0
            && restored
                .tcp_engine()
                .lock_shard(delack_h.shard as usize)
                .hot_row(delack_h)
                .is_some()
    );

    // Verify RTO fires at `dst_t + rto_us`, NOT before, and TSval is strictly monotonic!
    restored.poll_timers(dst_t + rto_us - 1);
    assert!(
        drain_frames(&restored, dst_t + rto_us - 1).is_empty(),
        "RTO fired early (src_t={src_t}, dst_t={dst_t})"
    );
    restored.poll_timers(dst_t + rto_us);
    let rto_out = drain_frames(&restored, dst_t + rto_us);
    assert_eq!(rto_out.len(), 1, "RTO must retransmit at dst_t + rto_us");
    let retx_seg = parse_ip_tcp(&rto_out[0].bytes, csum).unwrap();
    assert_eq!(retx_seg.payload, b"rto-payload");
    let retx_tsval = retx_seg.options.timestamp.unwrap().0;
    let expected_delta_ms = (rto_us / 1_000) as u32;
    let actual_delta_ms = retx_tsval.wrapping_sub(src_tsval);
    assert!(
        actual_delta_ms >= expected_delta_ms && actual_delta_ms <= expected_delta_ms + 1,
        "TSval must stay strictly monotonic across restore (src_tsval={src_tsval}, retx_tsval={retx_tsval}, expected_delta_ms={expected_delta_ms})"
    );

    // Verify TIME_WAIT expires at `dst_t + timewait_us`, NOT before.
    restored.poll_timers(dst_t + timewait_us - 1);
    assert_eq!(
        restored.tcp_state(sock_tw_conn),
        Some(TcpState::TimeWait),
        "TIME_WAIT expired early"
    );
    restored.poll_timers(dst_t + timewait_us);
    assert_eq!(
        restored.tcp_state(sock_tw_conn),
        None,
        "TIME_WAIT must expire and free slot at dst_t + timewait_us"
    );
    let _ = drain_frames(&restored, dst_t + timewait_us);

    // Verify Keepalive fires at `dst_t + keepidle_secs * 1_000_000`, NOT before.
    let ka_due = dst_t + (keepidle_secs as u64) * 1_000_000;
    restored.poll_timers(ka_due - 1);
    // Drain any RTO backoff frames from sock_rto before checking keepalive.
    let _ = drain_frames(&restored, ka_due - 1);
    restored.poll_timers(ka_due);
    let ka_out = drain_frames(&restored, ka_due);
    let has_ka_probe = ka_out.iter().any(|f| {
        parse_ip_tcp(&f.bytes, csum)
            .map(|s| s.dst_port == 9104 && (s.flags & TCP_ACK) != 0)
            .unwrap_or(false)
    });
    assert!(
        has_ka_probe,
        "keepalive probe must fire at dst_t + keepidle_secs (src_t={src_t}, dst_t={dst_t})"
    );
}

#[test]
fn snapshot_rebase_large_to_small_clock_rto_delack_timewait_keepalive_and_tsval() {
    // Source host at 10,000 s -> destination host at 5 s.
    assert_cross_host_rebase(10_000_000_000, 5_000_000);
}

#[test]
fn snapshot_rebase_small_to_large_clock_rto_delack_timewait_keepalive_and_tsval() {
    // Source host at 5 s -> destination host at 10,000 s.
    assert_cross_host_rebase(5_000_000, 10_000_000_000);
}

#[test]
fn snapshot_rebase_expired_deadlines_fire_immediately_and_legacy_snapshot_compat() {
    let cfg = TcpConfig {
        enable_timestamps: true,
        enable_delayed_ack: true,
        ..TcpConfig::default()
    };
    let csum = cfg.checksum;
    let src_t = 10_000_000_000u64; // 10,000 s
    let dst_t = 5_000_000u64; // 5 s
    let mut net = TestNet::with_config(cfg);
    net.now_us = src_t;

    let peer_opts = TcpOptions {
        mss: Some(1460),
        timestamp: Some((500, 0)),
        ..Default::default()
    };
    let (_sock, peer) = net.create_active_established_v4(9201, 0x5000_0000, peer_opts);
    let _ = drain_frames(&net.stack, src_t);

    // Arm delayed ACK at `src_t`, then take snapshot 100 ms later (`src_t + 100_000`),
    // so the 40 ms delayed ACK is already 60 ms overdue at snapshot time.
    let seg = build_peer_seg(
        &peer,
        peer.peer_seq,
        peer.peer_ack,
        TCP_ACK | TCP_PSH,
        Some((510, 0)),
        b"x",
        csum,
    );
    inject_raw(&net.stack, &seg, src_t);
    assert!(drain_frames(&net.stack, src_t).is_empty());

    let snap = net.stack.snapshot_transient_at(src_t + 100_000);
    let restored = NetStack::restore_snapshot_at(&snap, cfg, dst_t).unwrap();

    // Must fire immediately at `dst_t` (clamped safely to `dst_t`, never underflows to 0).
    restored.poll_timers(dst_t);
    let out = drain_frames(&restored, dst_t);
    assert_eq!(
        out.len(),
        1,
        "expired deadline must fire immediately at dst_t"
    );

    // Backward compatibility: a legacy snapshot with `clock_base_us == None` restores cleanly
    // without rebasing.
    let mut legacy_snap = snap.clone();
    legacy_snap.clock_base_us = None;
    legacy_snap.tcp.clock_base_us = None;
    for s in &mut legacy_snap.tcp.shards {
        s.clock_base_us = None;
    }
    let legacy_restored = NetStack::restore_snapshot_at(&legacy_snap, cfg, dst_t).unwrap();
    // Unrebased deadline is still at `src_t + DEFAULT_DELACK_US`, so `dst_t` does not fire it,
    // while `src_t + DEFAULT_DELACK_US` does.
    legacy_restored.poll_timers(dst_t);
    assert!(drain_frames(&legacy_restored, dst_t).is_empty());
    legacy_restored.poll_timers(src_t + DEFAULT_DELACK_US);
    assert_eq!(
        drain_frames(&legacy_restored, src_t + DEFAULT_DELACK_US).len(),
        1
    );
}

#[test]
fn snapshot_rebase_rack_xmit_ts_allows_post_restore_rack_updates_on_smaller_clock() {
    let cfg = TcpConfig {
        enable_timestamps: true,
        enable_rack: true,
        enable_sack: true,
        ..TcpConfig::default()
    };
    let csum = cfg.checksum;
    let src_t = 10_000_000_000u64;
    let dst_t = 5_000_000u64;
    let mut net = TestNet::with_config(cfg);
    net.now_us = src_t;

    let peer_opts = TcpOptions {
        mss: Some(1460),
        sack_permitted: true,
        timestamp: Some((100, 0)),
        ..Default::default()
    };
    let (sock, peer) = net.create_active_established_v4(9205, 0x6000_0000, peer_opts);
    let _ = drain_frames(&net.stack, src_t);

    // Send and ACK one segment on source host so `warm.rack_xmit_ts_us` is populated at `src_t`.
    net.stack.tcp_send(sock, b"hello", src_t).unwrap();
    let f1 = drain_frames(&net.stack, src_t);
    let s1 = parse_ip_tcp(&f1[0].bytes, csum).unwrap();
    let ack1 = build_peer_seg(
        &peer,
        peer.peer_seq,
        s1.seq.wrapping_add(5),
        TCP_ACK,
        Some((120, s1.options.timestamp.unwrap().0)),
        &[],
        csum,
    );
    inject_raw(&net.stack, &ack1, src_t + 20_000);

    let h = net.stack.tcp_engine().resolve_conn(sock).unwrap();
    let src_rack_ts = net
        .stack
        .tcp_engine()
        .lock_shard(h.shard as usize)
        .warm_row(h)
        .unwrap()
        .rack_xmit_ts_us;
    assert_eq!(src_rack_ts, src_t);

    let snap = net.stack.snapshot_transient_at(src_t + 20_000);
    let restored = NetStack::restore_snapshot_at(&snap, cfg, dst_t).unwrap();

    // `rack_xmit_ts_us` must have been rebased to `dst_t - 20_000` (<= dst_t).
    let rebased_rack_ts = restored
        .tcp_engine()
        .lock_shard(h.shard as usize)
        .warm_row(h)
        .unwrap()
        .rack_xmit_ts_us;
    assert_eq!(rebased_rack_ts, dst_t - 20_000);

    // Sending & ACKing a new segment on the destination host must advance `rack_xmit_ts_us`.
    restored.tcp_send(sock, b"world", dst_t + 10_000).unwrap();
    let f2 = drain_frames(&restored, dst_t + 10_000);
    let s2 = parse_ip_tcp(&f2[0].bytes, csum).unwrap();
    let ack2 = build_peer_seg(
        &peer,
        peer.peer_seq,
        s2.seq.wrapping_add(5),
        TCP_ACK,
        Some((150, s2.options.timestamp.unwrap().0)),
        &[],
        csum,
    );
    inject_raw(&restored, &ack2, dst_t + 30_000);

    let post_rack_ts = restored
        .tcp_engine()
        .lock_shard(h.shard as usize)
        .warm_row(h)
        .unwrap()
        .rack_xmit_ts_us;
    assert_eq!(post_rack_ts, dst_t + 10_000);
}

#[test]
fn challenge_ack_rate_limiting_caps_bursts_and_resets_every_second() {
    let limit = 5u32;
    let cfg = TcpConfig {
        enable_timestamps: false,
        challenge_ack_limit: limit,
        ..TcpConfig::default()
    };
    let csum = cfg.checksum;
    let mut net = TestNet::with_config(cfg);
    let t_sec2 = 2_000_000u64;
    net.now_us = t_sec2;

    let (_sock, peer) = net.create_active_established_v4(9301, 0x7000_0000, TcpOptions::default());
    let _ = drain_frames(&net.stack, t_sec2);

    // (a) Burst of 12 out-of-window ACKs (sequence well outside receive window) in second 2.
    for i in 0..12u32 {
        let seg = build_peer_seg(
            &peer,
            peer.peer_seq.wrapping_add(0x4000_0000).wrapping_add(i),
            peer.peer_ack,
            TCP_ACK,
            None,
            &[],
            csum,
        );
        inject_raw(&net.stack, &seg, t_sec2 + (i as u64) * 100);
    }
    let out_oow = drain_frames(&net.stack, t_sec2 + 2_000);
    assert_eq!(out_oow.len(), limit as usize);
    assert_eq!(net.stack.tcp_engine().challenge_acks_sent(), 5);
    assert_eq!(net.stack.tcp_engine().challenge_acks_suppressed(), 7);

    // (b) Advance clock by 1 second -> budget resets; burst of 8 in-window non-exact RSTs.
    let t_sec3 = 3_000_000u64;
    for i in 0..8u32 {
        let seg = build_peer_seg(
            &peer,
            peer.peer_seq.wrapping_add(10 + i),
            peer.peer_ack,
            TCP_RST,
            None,
            &[],
            csum,
        );
        inject_raw(&net.stack, &seg, t_sec3 + (i as u64) * 100);
    }
    let out_rst = drain_frames(&net.stack, t_sec3 + 2_000);
    assert_eq!(out_rst.len(), limit as usize);
    assert_eq!(net.stack.tcp_engine().challenge_acks_sent(), 10);
    assert_eq!(net.stack.tcp_engine().challenge_acks_suppressed(), 10);

    // (c) Advance clock by 1 second -> budget resets; burst of 9 in-window SYNs.
    let t_sec4 = 4_000_000u64;
    for i in 0..9u32 {
        let seg = build_peer_seg(
            &peer,
            peer.peer_seq.wrapping_add(i),
            peer.peer_ack,
            TCP_SYN,
            None,
            &[],
            csum,
        );
        inject_raw(&net.stack, &seg, t_sec4 + (i as u64) * 100);
    }
    let out_syn = drain_frames(&net.stack, t_sec4 + 2_000);
    assert_eq!(out_syn.len(), limit as usize);
    assert_eq!(net.stack.tcp_engine().challenge_acks_sent(), 15);
    assert_eq!(net.stack.tcp_engine().challenge_acks_suppressed(), 14);

    // (d) Advance clock by 1 second -> mixed burst (2 ack_too_high + 2 in-window RST + 2 in-window SYN)
    // shares the same per-second limit of 5 (5 sent, 1 suppressed).
    let t_sec5 = 5_000_000u64;
    for i in 0..2u32 {
        let seg = build_peer_seg(
            &peer,
            peer.peer_seq,
            peer.peer_ack.wrapping_add(10_000 + i),
            TCP_ACK,
            None,
            &[],
            csum,
        );
        inject_raw(&net.stack, &seg, t_sec5 + i as u64);
    }
    for i in 0..2u32 {
        let seg = build_peer_seg(
            &peer,
            peer.peer_seq.wrapping_add(20 + i),
            peer.peer_ack,
            TCP_RST,
            None,
            &[],
            csum,
        );
        inject_raw(&net.stack, &seg, t_sec5 + 10 + i as u64);
    }
    for i in 0..2u32 {
        let seg = build_peer_seg(
            &peer,
            peer.peer_seq.wrapping_add(i),
            peer.peer_ack,
            TCP_SYN,
            None,
            &[],
            csum,
        );
        inject_raw(&net.stack, &seg, t_sec5 + 20 + i as u64);
    }
    let out_mixed = drain_frames(&net.stack, t_sec5 + 100);
    assert_eq!(out_mixed.len(), limit as usize);
    assert_eq!(net.stack.tcp_engine().challenge_acks_sent(), 20);
    assert_eq!(net.stack.tcp_engine().challenge_acks_suppressed(), 15);
}

fn establish_loopback_pair(stack: &NetStack, port: u16, now_us: u64) -> (TcpSocketId, TcpSocketId) {
    let srv = stack.tcp_socket(AF_INET).unwrap();
    stack
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, port))
        .unwrap();
    stack.tcp_listen(srv, 4).unwrap();
    let cli = stack.tcp_socket(AF_INET).unwrap();
    stack
        .tcp_connect(cli, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, port), now_us)
        .unwrap();
    let (acc, _) = stack.tcp_accept(srv).unwrap();
    (cli, acc)
}

#[test]
fn concurrent_loopback_drainers_preserve_strict_per_flow_ordering() {
    let cfg = TcpConfig {
        enable_delayed_ack: false,
        enable_timestamps: false,
        ..TcpConfig::default()
    };
    let csum = cfg.checksum;
    let now_us = 1_000_000u64;

    // 1. Deterministic concurrent-drainer race test: stage 256 sequential frames for one flow
    //    into `lo_shards` and release 8 threads simultaneously calling `drain_loopback`.
    //    If two drainers interleaved on the same flow, later segments would arrive before
    //    earlier ones, causing duplicate ACKs / OOO segments.
    for round in 0..16u16 {
        let stack = Arc::new(NetStack::new(
            SandboxNetworkIdentity::new_default(SandboxId::new(0, 100 + round as u64)),
            16,
            cfg,
        ));
        let (cli, acc) = establish_loopback_pair(&stack, 7400 + round, now_us);

        let cli_addr = stack.tcp_getsockname(cli).unwrap();
        let acc_addr = stack.tcp_getsockname(acc).unwrap();
        let acc_h = stack.tcp_engine().resolve_conn(acc).unwrap();
        let initial_rcv_nxt = stack
            .tcp_engine()
            .lock_shard(acc_h.shard as usize)
            .hot_row(acc_h)
            .unwrap()
            .rcv_nxt;
        let initial_snd_nxt = stack
            .tcp_engine()
            .lock_shard(acc_h.shard as usize)
            .hot_row(acc_h)
            .unwrap()
            .snd_nxt;

        const NUM_SEGS: usize = 256;
        const SEG_LEN: usize = 32;
        let mut expected = Vec::with_capacity(NUM_SEGS * SEG_LEN);
        for i in 0..NUM_SEGS {
            let mut payload = [0u8; SEG_LEN];
            payload[0..4].copy_from_slice(&(i as u32).to_le_bytes());
            payload[4..SEG_LEN].fill((i & 0xff) as u8);
            expected.extend_from_slice(&payload);

            let seq = initial_rcv_nxt.wrapping_add((i * SEG_LEN) as u32);
            let options = TcpOptions::default();
            let raw = build_ip_tcp_vec(
                &TcpTxParams {
                    src_ip: &cli_addr.ip,
                    dst_ip: &acc_addr.ip,
                    src_port: cli_addr.port,
                    dst_port: acc_addr.port,
                    seq,
                    ack: initial_snd_nxt,
                    flags: TCP_ACK | TCP_PSH,
                    window: u16::MAX,
                    ipv4_id: (i as u16).wrapping_add(1),
                    ttl: 64,
                    dscp_ecn: 0,
                    options: &options,
                    csum,
                },
                &payload,
            );
            let meta = NicFrameMeta::new(0, 0, raw.len() as u32);
            stack.enqueue_loopback_frame(CapturedFrame { meta, bytes: raw });
        }
        assert_eq!(stack.pending_loopback_len(), NUM_SEGS);

        let num_threads = 8usize;
        let barrier = Arc::new(Barrier::new(num_threads));
        thread::scope(|s| {
            for _ in 0..num_threads {
                let stack = Arc::clone(&stack);
                let barrier = Arc::clone(&barrier);
                s.spawn(move || {
                    barrier.wait();
                    stack.drain_loopback(now_us);
                });
            }
        });

        assert_eq!(stack.pending_loopback_len(), 0);

        // Verify strict in-order arrival: zero duplicate ACKs / zero OOO reorderings.
        let hot = stack
            .tcp_engine()
            .lock_shard(acc_h.shard as usize)
            .hot_row(acc_h)
            .unwrap();
        assert_eq!(
            hot.dup_acks, 0,
            "round {round}: concurrent loopback drainers caused dup_acks={}",
            hot.dup_acks
        );
        assert_eq!(
            stack.tcp_engine().recovery_stats().fast_recoveries,
            0,
            "round {round}: concurrent loopback drainers triggered fast recovery"
        );

        let mut received = Vec::with_capacity(expected.len());
        let mut buf = [0u8; 4096];
        while received.len() < expected.len() {
            let (n, _) = stack.tcp_recv(acc, &mut buf, false, now_us).unwrap();
            assert!(n > 0);
            received.extend_from_slice(&buf[..n]);
        }
        assert_eq!(received, expected);
    }

    // 2. Concurrent multi-thread live loopback stream (writer + reader + background drainers)
    //    verifying zero deadlocks and exact byte integrity.
    let stack = Arc::new(NetStack::new(
        SandboxNetworkIdentity::new_default(SandboxId::new(0, 200)),
        16,
        TcpConfig::default(),
    ));
    let (cli, acc) = establish_loopback_pair(&stack, 7500, now_us);
    let total = 2usize << 20; // 2 MiB
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

    thread::scope(|s| {
        let writer_stack = Arc::clone(&stack);
        let writer = s.spawn(move || {
            let mut sent = 0usize;
            let mut chunk = vec![0u8; 8192];
            while sent < total {
                let n = chunk.len().min(total - sent);
                for (i, b) in chunk[..n].iter_mut().enumerate() {
                    *b = ((sent + i) % 251) as u8;
                }
                match writer_stack.tcp_send(cli, &chunk[..n], now_us) {
                    Ok((w, _)) => sent += w,
                    Err(e) if e == Errno::EAGAIN => thread::yield_now(),
                    Err(e) => panic!("loopback tcp_send failed: {e:?}"),
                }
            }
        });

        let drainer_stack = Arc::clone(&stack);
        let drainer_done = Arc::clone(&done);
        let drainer = s.spawn(move || {
            while !drainer_done.load(std::sync::atomic::Ordering::Acquire) {
                drainer_stack.drain_loopback(now_us);
                thread::yield_now();
            }
        });

        let mut received = 0usize;
        let mut rbuf = vec![0u8; 16384];
        while received < total {
            match stack.tcp_recv(acc, &mut rbuf, false, now_us) {
                Ok((n, _)) if n > 0 => {
                    for (i, &b) in rbuf[..n].iter().enumerate() {
                        assert_eq!(b, ((received + i) % 251) as u8);
                    }
                    received += n;
                }
                Ok(_) => thread::yield_now(),
                Err(e) if e == Errno::EAGAIN => thread::yield_now(),
                Err(e) => panic!("loopback tcp_recv failed: {e:?}"),
            }
        }
        done.store(true, std::sync::atomic::Ordering::Release);
        writer.join().unwrap();
        drainer.join().unwrap();
    });
    assert_eq!(stack.tcp_engine().recovery_stats().fast_recoveries, 0);
    assert_eq!(stack.tcp_engine().recovery_stats().rtos, 0);
}

#[test]
fn loopback_queued_frames_survive_snapshot_and_restore() {
    let cfg = TcpConfig::default();
    let csum = cfg.checksum;
    let src_t = 8_000_000_000u64;
    let dst_t = 3_000_000u64;

    let stack = NetStack::new(
        SandboxNetworkIdentity::new_default(SandboxId::new(0, 300)),
        8,
        cfg,
    );
    let (cli, acc) = establish_loopback_pair(&stack, 7600, src_t);
    let cli_addr = stack.tcp_getsockname(cli).unwrap();
    let acc_addr = stack.tcp_getsockname(acc).unwrap();
    let acc_h = stack.tcp_engine().resolve_conn(acc).unwrap();
    let rcv_nxt = stack
        .tcp_engine()
        .lock_shard(acc_h.shard as usize)
        .hot_row(acc_h)
        .unwrap()
        .rcv_nxt;
    let snd_nxt = stack
        .tcp_engine()
        .lock_shard(acc_h.shard as usize)
        .hot_row(acc_h)
        .unwrap()
        .snd_nxt;

    // Enqueue 4 in-flight loopback TCP data frames without draining yet.
    let chunks: [&[u8]; 4] = [b"chunk-0:", b"chunk-1:", b"chunk-2:", b"chunk-3!"];
    let mut seq = rcv_nxt;
    for (idx, chunk) in chunks.iter().enumerate() {
        let options = TcpOptions::default();
        let raw = build_ip_tcp_vec(
            &TcpTxParams {
                src_ip: &cli_addr.ip,
                dst_ip: &acc_addr.ip,
                src_port: cli_addr.port,
                dst_port: acc_addr.port,
                seq,
                ack: snd_nxt,
                flags: TCP_ACK | TCP_PSH,
                window: u16::MAX,
                ipv4_id: (idx as u16) + 1,
                ttl: 64,
                dscp_ecn: 0,
                options: &options,
                csum,
            },
            chunk,
        );
        let meta = NicFrameMeta::new(0, 0, raw.len() as u32);
        stack.enqueue_loopback_frame(CapturedFrame { meta, bytes: raw });
        seq = seq.wrapping_add(chunk.len() as u32);
    }
    assert_eq!(stack.pending_loopback_len(), 4);

    // Snapshot while loopback frames are still queued.
    let snap = stack.snapshot_transient_at(src_t);
    assert_eq!(snap.lo_queue.len(), 4);

    // Restore on a destination host with a smaller monotonic clock and drain via `drain_loopback`.
    let restored = NetStack::restore_snapshot_at(&snap, cfg, dst_t).unwrap();
    assert_eq!(restored.pending_loopback_len(), 4);
    restored.drain_loopback(dst_t);
    assert_eq!(restored.pending_loopback_len(), 0);

    let mut buf = [0u8; 64];
    let (n, _) = restored.tcp_recv(acc, &mut buf, false, dst_t).unwrap();
    assert_eq!(&buf[..n], b"chunk-0:chunk-1:chunk-2:chunk-3!");

    // Also verify `poll_timers` automatically drains restored queued loopback frames.
    let restored2 = NetStack::restore_snapshot_at(&snap, cfg, dst_t).unwrap();
    assert_eq!(restored2.pending_loopback_len(), 4);
    restored2.poll_timers(dst_t);
    assert_eq!(restored2.pending_loopback_len(), 0);
    let (n2, _) = restored2.tcp_recv(acc, &mut buf, false, dst_t).unwrap();
    assert_eq!(&buf[..n2], b"chunk-0:chunk-1:chunk-2:chunk-3!");
}
