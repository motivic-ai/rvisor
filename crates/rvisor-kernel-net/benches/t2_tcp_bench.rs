#![forbid(unsafe_code)]

//! Committed release benchmark suite for Packages T2 & T8 (`rvisor-kernel-net`).
//!
//! Run in release mode with one command:
//! ```bash
//! cargo bench -p rvisor-kernel-net --bench t2_tcp_bench
//! ```
//!
//! Measures:
//! 1. Single-flow 1500 B & 64 KiB GSO bulk throughput + 64 B RTT (Software & Offloaded).
//! 2. Multi-core scaling (1, 2, 4, 8, 16, 32 threads at 64, 256, 1,024 flows across 32 shards).
//! 3. 1k / 10k / 50k established TCP connections snapshot pause (1%, 10%, 100% dirty) & RSS delta.
//! 4. Egress port-block NAT translation throughput (Mpps / Gbps, Software RFC 1624 & Offloaded).
//! 5. M8 chained schema upgrades (`V1 -> V2`, `V2 -> V3`, `V3 -> V2` rollback) at 10k / 50k conns.
//! 6. `NetStack` TX path (`tcp_send` -> `tx_queue` -> `drain_tx_batch`, ACKs via `process_rx_batch`):
//!    one flow single-threaded, one flow with a sender and a NIC thread, 8 flows with 8 senders
//!    and one NIC thread, and a 64 B round trip. `-- netstack` runs only this section.
//! 7. One flow between two `NetStack`s over an emulated link (one-way delay, 10 Gbps bottleneck)
//!    in virtual time, so goodput is set by the windows and not by this host's load.
//!    `-- bdp` runs only this section; `-- bulk` runs only section 1.
//! 8. One flow allowed a 4 MiB window (`SO_SNDBUF`) through a 2 Gbps bottleneck behind a
//!    512 KiB drop-tail queue (the warden-switch NIC ring), against an unbounded queue, in
//!    virtual time: slow start overshoots the queue, and recovery must not need an RTO.
//!    `-- burst` runs only this section.
//! 9. Handshakes through a listener (connect, accept, reset) with other listeners bound, which
//!    is the listener lookup unmatched SYNs take. `-- accept` runs only this section.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{AF_INET, DeferredActions, SOL_SOCKET, SandboxEpoch};
use rvisor_kernel_net::nat::{EgressPortBlock, NatOutcome, NatTable};
use rvisor_kernel_net::stack::{NetStack, PathSpec, PeerConnState, TestNet, TwoNodeLink};
use rvisor_kernel_net::tcp::{
    ShardSnapshot, SocketAddr, TABLE_BYTES_PER_CONN_V1, TcpConfig, TcpEngine, TcpShard,
};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{
    CapturedFrame, ChecksumMode, NIC_FLAG_TX_CSUM, NicFrameMeta, SlabTxSink, VecTxSink,
};
use rvisor_kernel_net::wire::tcp::{
    TCP_ACK, TCP_PSH, TCP_SYN, TcpOptions, TcpTxParams, build_ip_tcp_vec, parse_ip_tcp,
};

fn current_rss_kib() -> isize {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Some(num) = rest.split_whitespace().next()
            && let Ok(val) = num.parse::<isize>()
        {
            return val;
        }
    }
    0
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

// ============================================================================
// 1. Single-Flow 1500 B & 64 KiB GSO Bulk Throughput + 64 B RTT
// ============================================================================

fn bench_single_flow_bulk(gso: bool, csum: ChecksumMode, total_bytes: usize) -> (f64, usize) {
    let cfg = TcpConfig {
        mtu: 1500,
        gso_enabled: gso,
        checksum: csum,
        default_rcvbuf: 256 * 1024,
        default_sndbuf: 256 * 1024,
        enable_timestamps: false,
        enable_delayed_ack: false,
        enable_rack: false,
        enable_tlp: false,
        enable_rcv_autotuning: false,
        ..TcpConfig::default()
    };

    let mut tx_shard = TcpShard::with_capacity(0, 64, cfg);
    let mut rx_shard = TcpShard::with_capacity(1, 64, cfg);
    let ip_a = IpAddrBytes::v4(10, 0, 0, 1);
    let ip_b = IpAddrBytes::v4(10, 0, 0, 2);

    let h_tx = tx_shard.insert_established(
        ip_a,
        10001,
        ip_b,
        20001,
        1000,
        5000,
        SandboxEpoch(1),
        1_000_000,
    );
    let h_rx = rx_shard.insert_established(
        ip_b,
        20001,
        ip_a,
        10001,
        5000,
        1000,
        SandboxEpoch(1),
        1_000_000,
    );

    let chunk = vec![0x5Au8; 64 * 1024];
    let mut rbuf = vec![0u8; 64 * 1024];
    let mut sink_a = SlabTxSink::with_capacity(512 * 1024, 512);
    let mut sink_b = SlabTxSink::with_capacity(128 * 1024, 512);
    let mut actions = DeferredActions::new();

    let mut sent = 0usize;
    let mut received = 0usize;
    let mut frames = 0usize;
    let mut now_us = 1_000_000u64;

    let t0 = Instant::now();
    while received < total_bytes {
        // Fill TX buffer up to socket send-buffer capacity (standard non-blocking bulk stream).
        while sent < total_bytes {
            let rem = (total_bytes - sent).min(chunk.len());
            match tx_shard.send(h_tx, &chunk[..rem], now_us, &mut sink_a) {
                Ok(n) if n > 0 => sent += n,
                _ => break,
            }
        }
        tx_shard.flush_pending_tx(now_us, &mut sink_a);

        let batch_mode = sink_a.len() > 1;
        for i in 0..sink_a.len() {
            let (_, raw) = sink_a.frame_bytes(i);
            if let Some(seg) = parse_ip_tcp(raw, csum) {
                rx_shard.on_segment(&seg, now_us, &mut sink_b, &mut actions, batch_mode);
                frames += 1;
            }
        }
        sink_a.reset();

        while let Ok(n) = rx_shard.recv(h_rx, &mut rbuf, false, now_us, &mut sink_b) {
            if n == 0 {
                break;
            }
            received += n;
        }
        if batch_mode {
            rx_shard.flush_pending_tx(now_us, &mut sink_b);
        }
        actions.clear();

        for i in 0..sink_b.len() {
            let (_, raw) = sink_b.frame_bytes(i);
            if let Some(seg) = parse_ip_tcp(raw, csum) {
                tx_shard.on_segment(&seg, now_us, &mut sink_a, &mut actions, false);
            }
        }
        sink_b.reset();
        actions.clear();
        now_us += 10;
    }

    let elapsed = t0.elapsed().as_secs_f64();
    let gbps = (received as f64 * 8.0) / (elapsed * 1e9);
    (gbps, frames)
}

fn bench_single_flow_rtt(csum: ChecksumMode, rounds: usize) -> (f64, f64) {
    let cfg = TcpConfig {
        mtu: 1500,
        checksum: csum,
        enable_timestamps: false,
        enable_delayed_ack: false,
        enable_rack: false,
        enable_tlp: false,
        enable_rcv_autotuning: false,
        ..TcpConfig::default()
    };

    let mut shard_a = TcpShard::with_capacity(0, 64, cfg);
    let mut shard_b = TcpShard::with_capacity(1, 64, cfg);
    let ip_a = IpAddrBytes::v4(10, 0, 0, 1);
    let ip_b = IpAddrBytes::v4(10, 0, 0, 2);

    let ha = shard_a.insert_established(
        ip_a,
        10002,
        ip_b,
        20002,
        1000,
        5000,
        SandboxEpoch(1),
        1_000_000,
    );
    let hb = shard_b.insert_established(
        ip_b,
        20002,
        ip_a,
        10002,
        5000,
        1000,
        SandboxEpoch(1),
        1_000_000,
    );

    // Enable TCP_NODELAY on both endpoints for 64-byte ping-pong RTT.
    let mut dummy = SlabTxSink::with_capacity(4096, 16);
    for (s, h) in [(&mut shard_a, ha), (&mut shard_b, hb)] {
        let mut o = s.opts_row(h).unwrap();
        o.opt_flags |= rvisor_kernel_net::tcp::OPT_FLAG_NODELAY;
        s.set_opts_row(h, o, 1_000_000, &mut dummy).unwrap();
    }

    let msg = [0x42u8; 64];
    let mut rbuf = [0u8; 64];
    let mut sink_a = SlabTxSink::with_capacity(16 * 1024, 16);
    let mut sink_b = SlabTxSink::with_capacity(16 * 1024, 16);
    let mut actions = DeferredActions::new();
    let mut samples_us = Vec::with_capacity(rounds);

    for r in 0..(rounds + 200) {
        let now_us = 1_000_000 + (r as u64) * 100;
        let t0 = Instant::now();

        sink_a.reset();
        shard_a.send(ha, &msg, now_us, &mut sink_a).unwrap();

        sink_b.reset();
        for i in 0..sink_a.len() {
            let (_, raw) = sink_a.frame_bytes(i);
            let seg = parse_ip_tcp(raw, csum).unwrap();
            shard_b.on_segment(&seg, now_us, &mut sink_b, &mut actions, false);
        }
        let n = shard_b
            .recv(hb, &mut rbuf, false, now_us, &mut sink_b)
            .unwrap();
        debug_assert_eq!(n, 64);
        shard_b.send(hb, &rbuf[..n], now_us, &mut sink_b).unwrap();

        sink_a.reset();
        for i in 0..sink_b.len() {
            let (_, raw) = sink_b.frame_bytes(i);
            let seg = parse_ip_tcp(raw, csum).unwrap();
            shard_a.on_segment(&seg, now_us, &mut sink_a, &mut actions, false);
        }
        let n2 = shard_a
            .recv(ha, &mut rbuf, false, now_us, &mut sink_a)
            .unwrap();
        debug_assert_eq!(n2, 64);
        actions.clear();

        if r >= 200 {
            samples_us.push(t0.elapsed().as_secs_f64() * 1e6);
        }
    }

    samples_us.sort_by(|a, b| a.total_cmp(b));
    (percentile(&samples_us, 0.50), percentile(&samples_us, 0.99))
}

// ============================================================================
// 2. Multi-Core Flow-Hash-Sharded Scaling (1..=32 threads x 64 / 256 / 1024 flows)
// ============================================================================

fn bench_multicore_scaling(
    num_shards: usize,
    num_flows: usize,
    threads: usize,
    pkts_per_thread: usize,
) -> (f64, f64) {
    let cfg = TcpConfig {
        checksum: ChecksumMode::Offloaded,
        enable_timestamps: false,
        enable_delayed_ack: false,
        enable_rack: false,
        enable_tlp: false,
        enable_rcv_autotuning: false,
        ..TcpConfig::default()
    };

    let engine = Arc::new(TcpEngine::new(
        num_shards,
        (num_flows / num_shards).max(16) * 2,
        cfg,
    ));
    let local_ip = IpAddrBytes::v4(10, 0, 0, 1);
    let remote_ip = IpAddrBytes::v4(10, 0, 0, 2);

    // Pre-establish `num_flows` connections distributed across shards, partitioned by thread!
    let mut per_shard_flows: Vec<Vec<(rvisor_kernel_net::tcp::ConnHandle, u16, u16)>> =
        vec![Vec::new(); num_shards];
    for i in 0..num_flows {
        let lp = 10000 + (i as u16);
        let rp = 20000 + (i as u16);
        let h = engine.insert_established(local_ip, lp, remote_ip, rp, 1000, 5000, 1_000_000);
        per_shard_flows[h.shard as usize].push((h, lp, rp));
    }

    let ready_barrier = Arc::new(Barrier::new(threads + 1));
    let start_barrier = Arc::new(Barrier::new(threads + 1));
    let mut handles = Vec::with_capacity(threads);

    // Assign disjoint shards to threads (RSS receive-side scaling model) when threads <= num_shards.
    for t in 0..threads {
        let eng = Arc::clone(&engine);
        let ready = Arc::clone(&ready_barrier);
        let start = Arc::clone(&start_barrier);
        let mut my_shards = Vec::new();
        for (s_idx, list) in per_shard_flows.iter().enumerate() {
            if s_idx % threads == t && !list.is_empty() {
                my_shards.push((s_idx, list.clone()));
            }
        }
        handles.push(thread::spawn(move || {
            if my_shards.is_empty() {
                ready.wait();
                start.wait();
                return (0usize, 0usize);
            }
            let payload_len = 1200usize;
            let payload = vec![0xABu8; payload_len];
            let opts = TcpOptions::default();
            // Pre-build a real wire IPv4+TCP frame per flow (patched seq per packet).
            let mut frames: Vec<Vec<Vec<u8>>> = my_shards
                .iter()
                .map(|(_, list)| {
                    list.iter()
                        .map(|&(_, lp, rp)| {
                            build_ip_tcp_vec(
                                &TcpTxParams {
                                    src_ip: &remote_ip,
                                    dst_ip: &local_ip,
                                    src_port: rp,
                                    dst_port: lp,
                                    seq: 5000,
                                    ack: 1000,
                                    flags: TCP_ACK | TCP_PSH,
                                    window: 65535,
                                    ipv4_id: 1,
                                    ttl: 64,
                                    dscp_ecn: 0,
                                    options: &opts,
                                    csum: ChecksumMode::Offloaded,
                                },
                                &payload,
                            )
                        })
                        .collect()
                })
                .collect();
            let mut rbuf = vec![0u8; 4096];
            let mut sink = SlabTxSink::with_capacity(64 * 1024, 128);
            let mut actions = DeferredActions::new();
            let mut seqs: Vec<Vec<u32>> = my_shards
                .iter()
                .map(|(_, list)| vec![5000u32; list.len()])
                .collect();

            ready.wait();
            start.wait();

            let mut processed = 0usize;
            let mut recv_bytes = 0usize;
            let mut round = 0usize;
            while processed < pkts_per_thread {
                for (si, (shard_idx, list)) in my_shards.iter().enumerate() {
                    let mut shard = eng.lock_shard(*shard_idx);
                    for (fi, &(h, _, _)) in list.iter().enumerate() {
                        if processed >= pkts_per_thread {
                            break;
                        }
                        sink.reset();
                        let seq = seqs[si][fi];
                        seqs[si][fi] = seq.wrapping_add(payload_len as u32);
                        let raw = &mut frames[si][fi];
                        raw[24..28].copy_from_slice(&seq.to_be_bytes());
                        let seg = parse_ip_tcp(raw, ChecksumMode::Offloaded).unwrap();
                        let now_us = 1_000_000 + (round as u64);
                        shard.on_segment(&seg, now_us, &mut sink, &mut actions, false);
                        if let Ok(n) = shard.recv(h, &mut rbuf, false, now_us, &mut sink) {
                            recv_bytes += n;
                        }
                        actions.clear();
                        processed += 1;
                    }
                }
                round += 1;
            }
            (processed, recv_bytes)
        }));
    }

    // Wait until every worker is spawned and initialized, then record t0 BEFORE releasing start_barrier!
    ready_barrier.wait();
    let t0 = Instant::now();
    start_barrier.wait();

    let mut total_pkts = 0usize;
    let mut total_bytes = 0usize;
    for jh in handles {
        let (p, b) = jh.join().unwrap();
        total_pkts += p;
        total_bytes += b;
    }
    let elapsed = t0.elapsed().as_secs_f64();
    assert_eq!(total_bytes, total_pkts * 1200);
    let mpps = (total_pkts as f64) / (elapsed * 1e6);
    let gbps = (total_pkts as f64 * (1200.0 + 40.0) * 8.0) / (elapsed * 1e9);
    (mpps, gbps)
}

// ============================================================================
// 3. Snapshot Pause & RSS Delta at 1k / 10k / 50k Established Connections
// ============================================================================

fn bench_snapshot_scale(num_conns: usize, runs: usize) {
    let rss_before = current_rss_kib();
    let cfg = TcpConfig {
        default_rcvbuf: 256 * 1024,
        default_sndbuf: 256 * 1024,
        ..TcpConfig::default()
    };
    let mut shard = TcpShard::with_capacity(0, num_conns, cfg);
    let local_ip = IpAddrBytes::v4(10, 0, 0, 1);
    let remote_ip = IpAddrBytes::v4(10, 0, 0, 2);

    let mut handles = Vec::with_capacity(num_conns);
    for i in 0..num_conns {
        let lp = 10000 + (i % 50000) as u16;
        let rp = 20000 + ((i / 50000) * 1000 + (i % 1000)) as u16;
        let h = shard.insert_established(
            local_ip,
            lp,
            remote_ip,
            rp,
            0x1000 + (i as u32) * 100,
            0x2000 + (i as u32) * 100,
            SandboxEpoch(1),
            1_000_000,
        );
        handles.push(h);
    }

    // Seed 4 KiB buffered payload on 10% of connections to measure CoW extent ref snapshotting too.
    let mut sink = SlabTxSink::with_capacity(16, 1); // intentionally full so send buffers data cleanly
    let payload = [0xABu8; 4096];
    for (i, &h) in handles.iter().enumerate() {
        if i % 10 == 0 {
            let _ = shard.send(h, &payload, 1_000_000, &mut sink);
        }
    }

    let rss_after = current_rss_kib();
    let rss_delta_mib = (rss_after - rss_before).max(0) as f64 / 1024.0;
    let mut snap = ShardSnapshot::default();

    for (label, active_n, stride) in [
        ("1% dirty (hot col)", (num_conns / 100).max(1), 1usize),
        ("10% dirty (hot col)", (num_conns / 10).max(1), 1usize),
        ("1% dirty (scattered)", (num_conns / 100).max(1), 64usize),
        ("100% dirty (full table)", num_conns, 1usize),
    ] {
        let mut times_ms = Vec::with_capacity(runs);
        let mut last_pages = 0;
        let mut last_bytes = 0;
        let mut last_extents = 0;
        for _ in 0..runs {
            shard.clear_all_dirty();
            if active_n == num_conns {
                shard.mark_all_dirty();
            } else {
                shard.touch_hot_rows(active_n, stride);
            }
            let t0 = Instant::now();
            shard.snapshot_dirty(&mut snap);
            times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            last_pages = snap.dirty_pages_total;
            last_bytes = snap.dirty_bytes_copied;
            last_extents = snap.extent_refs_snapshotted;
        }
        times_ms.sort_by(|a, b| a.total_cmp(b));
        println!(
            "| {:>6} | {:<23} | {:>7.2} MiB | {:>5} | {:>7.1} KiB | {:>6} | {:>7.3} ms | {:>7.3} ms |",
            num_conns,
            label,
            rss_delta_mib,
            last_pages,
            last_bytes as f64 / 1024.0,
            last_extents,
            percentile(&times_ms, 0.50),
            percentile(&times_ms, 0.99),
        );
    }
}

// ============================================================================
// 4. Egress Port-Block NAT Translation Throughput (Mpps & Gbps)
// ============================================================================

fn bench_nat_throughput(csum_offload: bool, iters: usize) -> (f64, f64) {
    let mut nat = NatTable::default();
    nat.add_egress_block(EgressPortBlock::new(
        1,
        Ipv4Addr::new(198, 51, 100, 10),
        4096,
        256,
    ));

    let local = IpAddrBytes::v4(100, 64, 0, 2);
    let remote = IpAddrBytes::v4(93, 184, 216, 34);
    let payload = [0x42u8; 1460];
    let opts = TcpOptions::default();
    let orig = build_ip_tcp_vec(
        &TcpTxParams {
            src_ip: &local,
            dst_ip: &remote,
            src_port: 45000,
            dst_port: 443,
            seq: 1000,
            ack: 2000,
            flags: TCP_ACK,
            window: 65535,
            ipv4_id: 1,
            ttl: 64,
            dscp_ecn: 0,
            options: &opts,
            csum: ChecksumMode::Software,
        },
        &payload,
    );

    let mut frame = orig.clone();
    let base_flags = if csum_offload { NIC_FLAG_TX_CSUM } else { 0 };
    let mut meta = NicFrameMeta::new(base_flags, 0, frame.len() as u32);
    // Warm up mapping.
    let res = nat.translate_outbound(&mut frame, &mut meta, 1_000);
    assert!(matches!(res, NatOutcome::Translated { .. }));

    // Prepare paired outbound + inbound packets to benchmark bidirectional steady-state translation!
    let mut out_pkt = orig;
    let mut in_pkt = build_ip_tcp_vec(
        &TcpTxParams {
            src_ip: &remote,
            dst_ip: &IpAddrBytes::v4(198, 51, 100, 10),
            src_port: 443,
            dst_port: 4096,
            seq: 2000,
            ack: 2460,
            flags: TCP_ACK,
            window: 65535,
            ipv4_id: 2,
            ttl: 64,
            dscp_ecn: 0,
            options: &opts,
            csum: ChecksumMode::Software,
        },
        &payload,
    );
    let out_save = out_pkt.clone();
    let in_save = in_pkt.clone();
    let in_meta = NicFrameMeta::new(0, 0, in_pkt.len() as u32);

    let t0 = Instant::now();
    for i in 0..iters {
        // Restore only the 20-byte IP + 20-byte TCP headers (no 1500B payload copy!).
        out_pkt[..40].copy_from_slice(&out_save[..40]);
        let r1 = nat.translate_outbound(&mut out_pkt, &mut meta, i as u64);
        debug_assert!(matches!(r1, NatOutcome::Translated { .. }));

        in_pkt[..40].copy_from_slice(&in_save[..40]);
        let r2 = nat.translate_inbound(&mut in_pkt, &in_meta, i as u64);
        debug_assert!(matches!(r2, NatOutcome::Translated { .. }));
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let total_pkts = (iters * 2) as f64;
    let mpps = total_pkts / (elapsed * 1e6);
    let gbps = (total_pkts * (frame.len() as f64) * 8.0) / (elapsed * 1e9);
    (mpps, gbps)
}

// ============================================================================
// 5. M8 Schema Upgrade Timing at 10k / 50k Connections
// ============================================================================

fn bench_m8_upgrades(num_conns: usize, runs: usize) {
    let mut v1_v2_us = Vec::with_capacity(runs);
    let mut v2_v3_ms = Vec::with_capacity(runs);
    let mut rb_us = Vec::with_capacity(runs);

    let local_ip = IpAddrBytes::v4(10, 0, 0, 1);
    let remote_ip = IpAddrBytes::v4(10, 0, 0, 2);

    for _ in 0..runs {
        let mut shard = TcpShard::with_capacity(0, num_conns, TcpConfig::default());
        for i in 0..num_conns {
            let lp = 10000 + (i % 50000) as u16;
            let rp = 20000 + ((i / 50000) * 1000 + (i % 1000)) as u16;
            shard.insert_established(
                local_ip,
                lp,
                remote_ip,
                rp,
                0x1000 + i as u32,
                0x2000 + i as u32,
                SandboxEpoch(1),
                1_000_000,
            );
        }

        let t0 = Instant::now();
        shard.upgrade_v1_to_v2().unwrap();
        v1_v2_us.push(t0.elapsed().as_secs_f64() * 1e6);

        let t1 = Instant::now();
        let migrated = shard.upgrade_v2_to_v3().unwrap();
        debug_assert_eq!(migrated, num_conns);
        v2_v3_ms.push(t1.elapsed().as_secs_f64() * 1e3);

        let t2 = Instant::now();
        shard.rollback_v3_to_v2().unwrap();
        rb_us.push(t2.elapsed().as_secs_f64() * 1e6);
    }

    v1_v2_us.sort_by(|a, b| a.total_cmp(b));
    v2_v3_ms.sort_by(|a, b| a.total_cmp(b));
    rb_us.sort_by(|a, b| a.total_cmp(b));
    println!(
        "| {:>6} | {:>8.2} us | {:>8.3} ms | {:>8.2} us |",
        num_conns,
        percentile(&v1_v2_us, 0.50),
        percentile(&v2_v3_ms, 0.50),
        percentile(&rb_us, 0.50),
    );
}

// ============================================================================
// 6. NetStack TX Path: tcp_send -> tx_queue -> drain_tx_batch, ACKs via process_rx_batch
// ============================================================================

const NS_CHUNK: usize = 16 * 1024;

fn netstack_config() -> TcpConfig {
    TcpConfig {
        checksum: ChecksumMode::Offloaded,
        enable_timestamps: false,
        enable_delayed_ack: false,
        ..TcpConfig::default()
    }
}

fn netstack_flows(
    n: usize,
) -> (
    TestNet,
    Vec<(rvisor_kernel_net::tcp::TcpSocketId, PeerConnState)>,
) {
    let mut net = TestNet::with_config(netstack_config());
    let opts = TcpOptions {
        mss: Some(1460),
        window_scale: Some(7),
        ..Default::default()
    };
    let flows = (0..n)
        .map(|i| net.create_active_established_v4(9000 + i as u16, 0x1000_0000, opts))
        .collect();
    (net, flows)
}

fn peer_frame(peer: &PeerConnState, seq: u32, ack: u32, payload: &[u8]) -> Vec<u8> {
    let opts = TcpOptions::default();
    build_ip_tcp_vec(
        &TcpTxParams {
            src_ip: &peer.peer_ip,
            dst_ip: &peer.local_ip,
            src_port: peer.peer_port,
            dst_port: peer.local_port,
            seq,
            ack,
            flags: if payload.is_empty() {
                TCP_ACK
            } else {
                TCP_ACK | TCP_PSH
            },
            window: u16::MAX,
            ipv4_id: 1,
            ttl: 64,
            dscp_ecn: 0,
            options: &opts,
            csum: ChecksumMode::Offloaded,
        },
        payload,
    )
}

/// NIC side of the peer: drain `tx_queue`, ACK the highest byte seen per flow. Returns
/// `false` once nothing is queued and nothing was newly acked.
fn netstack_pump(
    stack: &NetStack,
    flows: &[(rvisor_kernel_net::tcp::TcpSocketId, PeerConnState)],
    acked: &mut [u32],
    sink: &mut VecTxSink,
    now_us: u64,
) -> bool {
    sink.clear();
    stack.drain_tx_batch(sink, now_us);
    let mut highest = acked.to_vec();
    for f in &sink.frames {
        let Some(seg) = parse_ip_tcp(&f.bytes, ChecksumMode::Offloaded) else {
            continue;
        };
        let Some(i) = flows.iter().position(|(_, p)| p.local_port == seg.src_port) else {
            continue;
        };
        let end = seg.seq.wrapping_add(seg.payload.len() as u32);
        if (end.wrapping_sub(highest[i]) as i32) > 0 {
            highest[i] = end;
        }
    }
    let mut acks = Vec::new();
    for (i, (_, peer)) in flows.iter().enumerate() {
        if highest[i] != acked[i] {
            acked[i] = highest[i];
            acks.push(peer_frame(peer, peer.peer_seq, acked[i], &[]));
        }
    }
    if acks.is_empty() {
        return false;
    }
    let batch: Vec<(NicFrameMeta, &[u8])> = acks
        .iter()
        .map(|a| (NicFrameMeta::new(0, 0, a.len() as u32), a.as_slice()))
        .collect();
    stack.process_rx_batch(&batch, now_us);
    true
}

/// `senders == 0`: one thread sends and pumps. Otherwise one sender thread per flow plus
/// this thread as the NIC thread. Returns goodput in Gbps.
fn bench_netstack_bulk(num_flows: usize, senders: usize, bytes_per_flow: usize) -> f64 {
    let (net, flows) = netstack_flows(num_flows);
    let stack = &net.stack;
    let start: Vec<u32> = flows.iter().map(|(_, p)| p.peer_ack).collect();
    let mut acked = start.clone();
    let mut sink = VecTxSink::new();
    let done = AtomicBool::new(false);
    let t0 = Instant::now();
    let now = || 2_000_000 + t0.elapsed().as_micros() as u64;
    let all_acked = |acked: &[u32]| {
        acked
            .iter()
            .zip(&start)
            .all(|(a, s)| a.wrapping_sub(*s) as usize >= bytes_per_flow)
    };
    let chunk = [0x5Au8; NS_CHUNK];
    if senders == 0 {
        let mut sent = vec![0usize; num_flows];
        while !all_acked(&acked) {
            for (i, (sock, _)) in flows.iter().enumerate() {
                while sent[i] < bytes_per_flow {
                    let want = NS_CHUNK.min(bytes_per_flow - sent[i]);
                    match stack.tcp_send(*sock, &chunk[..want], now()) {
                        Ok((n, _)) if n > 0 => sent[i] += n,
                        _ => break,
                    }
                }
            }
            netstack_pump(stack, &flows, &mut acked, &mut sink, now());
        }
    } else {
        thread::scope(|s| {
            for (sock, _) in &flows {
                let (done, chunk) = (&done, &chunk);
                s.spawn(move || {
                    let mut sent = 0usize;
                    while sent < bytes_per_flow && !done.load(Ordering::Acquire) {
                        let want = NS_CHUNK.min(bytes_per_flow - sent);
                        match stack.tcp_send(*sock, &chunk[..want], now()) {
                            Ok((n, _)) => sent += n,
                            Err(e) if e == Errno::EAGAIN => thread::yield_now(),
                            Err(e) => panic!("tcp_send: {e:?}"),
                        }
                    }
                });
            }
            while !all_acked(&acked) {
                if !netstack_pump(stack, &flows, &mut acked, &mut sink, now()) {
                    thread::yield_now();
                }
            }
            done.store(true, Ordering::Release);
        });
    }
    let elapsed = t0.elapsed().as_secs_f64();
    (num_flows * bytes_per_flow) as f64 * 8.0 / (elapsed * 1e9)
}

/// 64 B request/response through `tcp_send` -> `drain_tx_batch` -> `process_rx_batch` -> `tcp_recv`.
fn bench_netstack_rtt(rounds: usize) -> (f64, f64) {
    let (net, flows) = netstack_flows(1);
    let stack = &net.stack;
    let (sock, peer) = flows[0];
    let _ = stack.tcp_setsockopt(
        sock,
        rvisor_kernel_net::abi::IPPROTO_TCP,
        1, // TCP_NODELAY
        &1i32.to_ne_bytes(),
        2_000_000,
    );
    let msg = [0x42u8; 64];
    let mut rbuf = [0u8; 64];
    let mut sink = VecTxSink::new();
    let mut peer_seq = peer.peer_seq;
    let mut samples = Vec::with_capacity(rounds);
    for r in 0..rounds + 200 {
        let now_us = 2_000_000 + r as u64 * 100;
        let t = Instant::now();
        stack.tcp_send(sock, &msg, now_us).unwrap();
        sink.clear();
        stack.drain_tx_batch(&mut sink, now_us);
        let seg = sink
            .frames
            .iter()
            .find_map(|f| {
                parse_ip_tcp(&f.bytes, ChecksumMode::Offloaded).filter(|s| !s.payload.is_empty())
            })
            .expect("data segment");
        let reply = peer_frame(&peer, peer_seq, seg.seq.wrapping_add(64), &msg);
        peer_seq = peer_seq.wrapping_add(64);
        stack.process_rx_batch(
            &[(NicFrameMeta::new(0, 0, reply.len() as u32), &reply)],
            now_us,
        );
        let n = stack.tcp_recv(sock, &mut rbuf, false, now_us).unwrap().0;
        assert_eq!(n, 64);
        sink.clear();
        stack.drain_tx_batch(&mut sink, now_us);
        if r >= 200 {
            samples.push(t.elapsed().as_secs_f64() * 1e6);
        }
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    (percentile(&samples, 0.50), percentile(&samples, 0.99))
}

/// Microseconds per handshake: connect, accept and reset `rounds` connections to one listener
/// while `others` listeners are bound on other ports.
fn bench_accept(others: u16, rounds: usize) -> f64 {
    let mut link = TwoNodeLink::new(TcpConfig {
        checksum: ChecksumMode::Offloaded,
        ..TcpConfig::default()
    });
    for port in 0..others {
        let s = link.b.tcp_socket(AF_INET).unwrap();
        link.b
            .tcp_bind(s, SocketAddr::v4(0, 0, 0, 0, 8000 + port))
            .unwrap();
        link.b.tcp_listen(s, 8).unwrap();
    }
    let srv = link.b.tcp_socket(AF_INET).unwrap();
    link.b
        .tcp_bind(srv, SocketAddr::v4(0, 0, 0, 0, 7000))
        .unwrap();
    link.b.tcp_listen(srv, 64).unwrap();
    let mut linger = [0u8; 8];
    linger[..4].copy_from_slice(&1i32.to_ne_bytes());
    let t = Instant::now();
    for _ in 0..rounds {
        let cli = link.a.tcp_socket(AF_INET).unwrap();
        link.a
            .tcp_connect(cli, SocketAddr::v4(10, 0, 0, 2, 7000), link.now_us)
            .unwrap();
        link.pump(8);
        let (conn, _) = link.b.tcp_accept(srv).expect("accepted");
        let _ = link.a.tcp_setsockopt(cli, 1, 13, &linger, link.now_us);
        let _ = link.a.tcp_close(cli, link.now_us);
        link.pump(8);
        let _ = link.b.tcp_close(conn, link.now_us);
    }
    t.elapsed().as_secs_f64() * 1e6 / rounds as f64
}

fn run_accept_section() {
    println!(
        "## 8. Handshakes through a listener (connect, accept, reset; 20,000 per rep, 7 reps: median [min-max])"
    );
    println!("| Other listeners bound | us per handshake |");
    println!("|---:|---:|");
    for others in [0u16, 16, 256] {
        let mut v: Vec<f64> = (0..7).map(|_| bench_accept(others, 20_000)).collect();
        v.sort_by(f64::total_cmp);
        println!("| {others} | {:.3} [{:.3}-{:.3}] |", v[3], v[0], v[6]);
    }
}

fn run_netstack_section() {
    const REPS: usize = 7;
    println!(
        "## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, {REPS} reps: median [min-max])"
    );
    println!("| Case | Result |");
    println!("|---|---:|");
    let cases: [(&str, usize, usize, usize); 3] = [
        ("1 flow, 1 thread (send + pump), Gbps", 1, 0, 256 << 20),
        ("1 flow, sender thread + NIC thread, Gbps", 1, 1, 256 << 20),
        (
            "8 flows, 8 sender threads + NIC thread, Gbps",
            8,
            8,
            32 << 20,
        ),
    ];
    let med = |mut v: Vec<f64>| {
        v.sort_by(|a, b| a.total_cmp(b));
        format!("{:.2} [{:.2}-{:.2}]", v[v.len() / 2], v[0], v[v.len() - 1])
    };
    for (label, flows, senders, bytes) in cases {
        let v = (0..REPS)
            .map(|_| bench_netstack_bulk(flows, senders, bytes))
            .collect();
        println!("| {label} | {} |", med(v));
    }
    let (p50, p99): (Vec<f64>, Vec<f64>) = (0..REPS).map(|_| bench_netstack_rtt(20_000)).unzip();
    println!("| 64 B round trip p50, us | {} |", med(p50));
    println!("| 64 B round trip p99, us | {} |\n", med(p99));
}

// ============================================================================
// 7. One Flow Over an Emulated Bandwidth-Delay Product (virtual time)
// ============================================================================

const BDP_LINK_GBPS: u64 = 10;

/// Frames in flight one way: delivered at `.0`, in order (constant delay, FIFO bottleneck).
#[derive(Default)]
struct BdpPath {
    queue: VecDeque<(u64, CapturedFrame)>,
    busy_until_ns: u64,
}

impl BdpPath {
    fn send(&mut self, frames: Vec<CapturedFrame>, now_us: u64, delay_us: u64, rate_gbps: u64) {
        for f in frames {
            let start = self.busy_until_ns.max(now_us * 1_000);
            self.busy_until_ns = start + f.bytes.len() as u64 * 8 / rate_gbps;
            let at = self.busy_until_ns.div_ceil(1_000) + delay_us;
            self.queue.push_back((at, f));
        }
    }

    fn deliver(&mut self, to: &NetStack, now_us: u64) {
        while self.queue.front().is_some_and(|(at, _)| *at <= now_us) {
            let (_, f) = self.queue.pop_front().unwrap();
            to.process_rx_batch(&[(f.meta, &f.bytes)], now_us);
        }
    }
}

fn drain(stack: &NetStack, now_us: u64) -> Vec<CapturedFrame> {
    let mut sink = VecTxSink::new();
    stack.drain_tx_batch(&mut sink, now_us);
    sink.frames
}

/// Bulk `total` bytes from `a` to `b` over a path with `rtt_us` round trip and a 10 Gbps
/// bottleneck. Returns (goodput in simulated Gbps, largest window `b` advertised in KiB).
const SO_SNDBUF: i32 = 7;

/// `so_sndbuf`: the application sets `SO_SNDBUF` to this (the stack doubles it, as Linux does)
/// instead of the sender running with `default_sndbuf`. Returns goodput, the largest advertised
/// window and the sender's `SO_SNDBUF` at the end, both in KiB.
fn bench_bdp_flow(
    rtt_us: u64,
    sndbuf: u32,
    so_sndbuf: Option<u32>,
    total: usize,
) -> (f64, u32, u32) {
    let cfg = TcpConfig {
        checksum: ChecksumMode::Offloaded,
        default_sndbuf: sndbuf,
        ..TcpConfig::default()
    };
    let link = TwoNodeLink::new(cfg);
    let (a, b) = (&link.a, &link.b);
    let one_way = rtt_us / 2;
    let (mut ab, mut ba) = (BdpPath::default(), BdpPath::default());
    let mut now = 1_000_000u64;

    let srv = b.tcp_socket(AF_INET).unwrap();
    b.tcp_bind(srv, SocketAddr::v4(0, 0, 0, 0, 7000)).unwrap();
    b.tcp_listen(srv, 8).unwrap();
    let cli = a.tcp_socket(AF_INET).unwrap();
    if let Some(v) = so_sndbuf {
        a.tcp_setsockopt(cli, SOL_SOCKET, SO_SNDBUF, &(v as i32).to_ne_bytes(), now)
            .unwrap();
    }
    a.tcp_connect(cli, SocketAddr::v4(10, 0, 0, 2, 7000), now)
        .unwrap();

    let chunk = vec![0x5Au8; 256 * 1024];
    let mut rbuf = vec![0u8; 1 << 20];
    let (mut sent, mut received) = (0usize, 0usize);
    let mut accepted = None;
    let mut max_wnd = 0u32;
    let mut wscale = 0u8;
    let mut start = None;
    while received < total {
        if accepted.is_none() {
            accepted = b.tcp_accept(srv).ok().map(|(s, _)| s);
        }
        if let Some(srv_sock) = accepted {
            start.get_or_insert(now);
            while sent < total {
                let want = chunk.len().min(total - sent);
                match a.tcp_send(cli, &chunk[..want], now) {
                    Ok((n, _)) if n > 0 => sent += n,
                    _ => break,
                }
            }
            while let Ok((n, _)) = b.tcp_recv(srv_sock, &mut rbuf, false, now) {
                if n == 0 {
                    break;
                }
                received += n;
            }
        }
        ab.send(drain(a, now), now, one_way, BDP_LINK_GBPS);
        let back = drain(b, now);
        for f in &back {
            if let Some(seg) = parse_ip_tcp(&f.bytes, ChecksumMode::Offloaded) {
                if let Some(ws) = seg.options.window_scale {
                    wscale = ws;
                }
                if seg.flags & TCP_SYN == 0 {
                    max_wnd = max_wnd.max((seg.window as u32) << wscale);
                }
            }
        }
        ba.send(back, now, one_way, BDP_LINK_GBPS);
        if received >= total {
            break;
        }

        let next = [
            ab.queue.front().map(|(t, _)| *t),
            ba.queue.front().map(|(t, _)| *t),
            a.next_timer_deadline_us(),
            b.next_timer_deadline_us(),
        ]
        .into_iter()
        .flatten()
        .min()
        .expect("a flow with data outstanding always has an event");
        now = next.max(now + 1);
        ab.deliver(b, now);
        ba.deliver(a, now);
        a.poll_timers(now);
        b.poll_timers(now);
    }
    let elapsed_us = now - start.unwrap();
    let gbps = total as f64 * 8.0 / (elapsed_us as f64 * 1e3);
    let mut out = [0u8; 4];
    a.tcp_getsockopt(cli, SOL_SOCKET, SO_SNDBUF, &mut out, now)
        .unwrap();
    (gbps, max_wnd / 1024, u32::from_ne_bytes(out) / 1024)
}

fn run_bdp_section() {
    const TOTAL: usize = 256 << 20;
    println!(
        "## 7. One Flow Over an Emulated Path ({BDP_LINK_GBPS} Gbps bottleneck, no loss, 256 MiB, virtual time)"
    );
    println!(
        "| RTT | BDP | Sender send buffer | Goodput (Gbps) | Largest advertised window (KiB) | Sender SO_SNDBUF at end (KiB) |"
    );
    println!("|---:|---:|---|---:|---:|---:|");
    let rows: [(u32, Option<u32>, &str); 3] = [
        (256 * 1024, None, "256 KiB default"),
        (256 * 1024, Some(128 * 1024), "SO_SNDBUF 128 KiB (256 KiB)"),
        (4 << 20, None, "4096 KiB default"),
    ];
    for rtt_us in [1_000u64, 10_000] {
        for (sndbuf, so_sndbuf, label) in rows {
            let (gbps, wnd, end) = bench_bdp_flow(rtt_us, sndbuf, so_sndbuf, TOTAL);
            println!(
                "| {} ms | {} KiB | {label} | {gbps:.3} | {wnd} | {end} |",
                rtt_us / 1_000,
                rtt_us * BDP_LINK_GBPS * 1_000 / 8 / 1024,
            );
        }
    }
    println!();
}

// ============================================================================
// 8. Slow-Start Overshoot of a Bounded Queue (virtual time)
// ============================================================================

fn run_burst_section() {
    const RATE_MBPS: u64 = 2_000;
    const RING_BYTES: u64 = 512 * 1024;
    const TOTAL: usize = 32 << 20;
    println!(
        "## 8. One Flow Through a 512 KiB Drop-Tail Queue ({RATE_MBPS} Mbps, SO_SNDBUF 4 MiB, 32 MiB, virtual time)"
    );
    println!(
        "| RTT | Queue | Goodput (Mbps) | Time (ms) | Frames dropped | Retransmits | Fast recoveries | RTOs | Undos |"
    );
    println!("|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    let mut traces = Vec::new();
    for rtt_us in [50u64, 200, 1_000, 5_000, 10_000] {
        for queue_bytes in [0, RING_BYTES] {
            let link = TwoNodeLink::new(TcpConfig {
                checksum: ChecksumMode::Offloaded,
                ..TcpConfig::default()
            });
            let path = |queue_bytes| PathSpec {
                delay_us: rtt_us / 2,
                rate_mbps: RATE_MBPS,
                queue_bytes,
                outage_us: None,
            };
            let run = link.bulk_over_path(path(queue_bytes), path(0), Some(2 << 20), TOTAL);
            let r = run.recovery;
            println!(
                "| {rtt_us} us | {} | {:.0} | {:.1} | {} | {} | {} | {} | {} |",
                if queue_bytes == 0 {
                    "unbounded".to_string()
                } else {
                    format!("{} KiB", queue_bytes / 1024)
                },
                run.goodput_mbps(),
                run.elapsed_us as f64 / 1e3,
                run.dropped,
                run.retransmits,
                r.fast_recoveries,
                r.rtos,
                r.undos,
            );
            if queue_bytes > 0 {
                traces.push((rtt_us, run.events));
            }
        }
    }
    println!();
    println!(
        "Loss events with the 512 KiB queue (time from the start, cwnd/ssthresh/flight in KiB):"
    );
    println!("```text");
    for (rtt_us, events) in traces {
        for e in events {
            println!(
                "rtt {rtt_us:>5} us  {:>9.3} ms  {:<12} cwnd {:>5} ssthresh {:>5} flight {:>5} sacked {:>5} retransmits {}",
                (e.at_us - 1_000_000) as f64 / 1e3,
                format!("{:?}", e.kind),
                e.cwnd / 1024,
                e.ssthresh / 1024,
                e.flight / 1024,
                e.sacked / 1024,
                e.retransmits,
            );
        }
    }
    println!("```");
    println!();
}

// ============================================================================
// 9. Slow-Start Overshoot Comparison (Phase 2 Step 9)
// ============================================================================

fn run_slowstart_section() {
    const RATE_MBPS: u64 = 2_000;
    const RING_BYTES: u64 = 512 * 1024;
    const TOTAL: usize = 32 << 20;
    const INTERLEAVED_ROUNDS: usize = 20;

    #[derive(Copy, Clone)]
    struct Variant {
        name: &'static str,
        max_sndbuf: u32,
        hystart_min_rtt_thresh_us: u32,
    }

    let variants = [
        Variant {
            name: "A: today (4 MiB, off)",
            max_sndbuf: 4 * 1024 * 1024,
            hystart_min_rtt_thresh_us: 0,
        },
        Variant {
            name: "B: HyStart++ RFC9406 (4ms)",
            max_sndbuf: 4 * 1024 * 1024,
            hystart_min_rtt_thresh_us: 4_000,
        },
        Variant {
            name: "C1: HyStart++ low (500us)",
            max_sndbuf: 4 * 1024 * 1024,
            hystart_min_rtt_thresh_us: 500,
        },
        Variant {
            name: "C2: HyStart++ low (250us)",
            max_sndbuf: 4 * 1024 * 1024,
            hystart_min_rtt_thresh_us: 250,
        },
        Variant {
            name: "D1: 1 MiB max_sndbuf (off)",
            max_sndbuf: 1024 * 1024,
            hystart_min_rtt_thresh_us: 0,
        },
        Variant {
            name: "D2: 1 MiB + HyStart++ 250us",
            max_sndbuf: 1024 * 1024,
            hystart_min_rtt_thresh_us: 250,
        },
    ];

    let run_case = |v: Variant,
                    rtt_us: u64,
                    rate_mbps: u64,
                    queue_bytes: u64,
                    so_sndbuf: Option<u32>,
                    total: usize| {
        let link = TwoNodeLink::new(TcpConfig {
            checksum: ChecksumMode::Offloaded,
            max_sndbuf: v.max_sndbuf,
            hystart_min_rtt_thresh_us: v.hystart_min_rtt_thresh_us,
            ..TcpConfig::default()
        });
        let path = |q| PathSpec {
            delay_us: rtt_us / 2,
            rate_mbps,
            queue_bytes: q,
            outage_us: None,
        };
        link.bulk_over_path(path(queue_bytes), path(0), so_sndbuf, total)
    };

    for (mode_label, so_sndbuf) in [
        ("Autotuned send buffer (no SO_SNDBUF)", None),
        (
            "Explicit SO_SNDBUF = 2 MiB (4 MiB doubled, burst workload)",
            Some(2 << 20),
        ),
    ] {
        println!(
            "## 9. Slow-Start Comparison — {mode_label} ({RATE_MBPS} Mbps, 512 KiB drop-tail queue, 32 MiB, virtual time)"
        );
        println!(
            "| RTT | Variant | Goodput (Mbps) | Time (ms) | Drops | Retrans | FastRec | RTOs |"
        );
        println!("|---:|---|---:|---:|---:|---:|---:|---:|");
        for rtt_us in [50u64, 200, 1_000, 5_000, 10_000, 20_000] {
            for &v in &variants {
                let run = run_case(v, rtt_us, RATE_MBPS, RING_BYTES, so_sndbuf, TOTAL);
                println!(
                    "| {rtt_us} us | {} | {:.0} | {:.1} | {} | {} | {} | {} |",
                    v.name,
                    run.goodput_mbps(),
                    run.elapsed_us as f64 / 1e3,
                    run.dropped,
                    run.retransmits,
                    run.recovery.fast_recoveries,
                    run.recovery.rtos,
                );
            }
        }
        println!();
    }

    println!(
        "## 9b. Lossless High-BDP Check (10 Gbps bottleneck, unbounded queue, 64 MiB, autotuned, virtual time)"
    );
    println!("| RTT | Variant | Goodput (Gbps) | Time (ms) | Retrans |");
    println!("|---:|---|---:|---:|---:|");
    for rtt_us in [1_000u64, 10_000] {
        for &v in &variants {
            let run = run_case(v, rtt_us, 10_000, 0, None, 64 << 20);
            println!(
                "| {} ms | {} | {:.3} | {:.1} | {} |",
                rtt_us / 1_000,
                v.name,
                run.goodput_mbps() / 1_000.0,
                run.elapsed_us as f64 / 1e3,
                run.retransmits,
            );
        }
    }
    println!();

    // 20 interleaved rounds measuring wall-clock cost + confirming 0-variance virtual-time metrics
    // across rotating variant order on 1 ms RTT 512 KiB bounded queue (8 MiB per trial).
    println!(
        "## 9c. {INTERLEAVED_ROUNDS} Interleaved Rounds (1 ms RTT, 2 Gbps, 512 KiB queue, 8 MiB, autotuned — median [min–max])"
    );
    let mut wall_ms: Vec<Vec<f64>> = vec![Vec::with_capacity(INTERLEAVED_ROUNDS); variants.len()];
    let mut drops: Vec<Vec<usize>> = vec![Vec::with_capacity(INTERLEAVED_ROUNDS); variants.len()];
    let mut retrans: Vec<Vec<u32>> = vec![Vec::with_capacity(INTERLEAVED_ROUNDS); variants.len()];
    let mut goodput: Vec<Vec<f64>> = vec![Vec::with_capacity(INTERLEAVED_ROUNDS); variants.len()];

    for round in 0..INTERLEAVED_ROUNDS {
        for offset in 0..variants.len() {
            let idx = (round + offset) % variants.len();
            let v = variants[idx];
            let t0 = Instant::now();
            let run = run_case(v, 1_000, RATE_MBPS, RING_BYTES, None, 8 << 20);
            wall_ms[idx].push(t0.elapsed().as_secs_f64() * 1e3);
            drops[idx].push(run.dropped);
            retrans[idx].push(run.retransmits);
            goodput[idx].push(run.goodput_mbps());
        }
    }

    println!(
        "| Variant | Goodput (Mbps) | Drops [min–max] | Retrans [min–max] | Wall time (ms) median [min–max] |"
    );
    println!("|---|---:|---:|---:|---:|");
    for (idx, v) in variants.iter().enumerate() {
        let mut w = wall_ms[idx].clone();
        w.sort_by(f64::total_cmp);
        let w_med = w[w.len() / 2];
        let mut g = goodput[idx].clone();
        g.sort_by(f64::total_cmp);
        let g_med = g[g.len() / 2];
        let d_min = *drops[idx].iter().min().unwrap();
        let d_max = *drops[idx].iter().max().unwrap();
        let r_min = *retrans[idx].iter().min().unwrap();
        let r_max = *retrans[idx].iter().max().unwrap();
        println!(
            "| {} | {:.0} | {} [{}–{}] | {} [{}–{}] | {:.2} [{:.2}–{:.2}] |",
            v.name,
            g_med,
            drops[idx][drops[idx].len() / 2],
            d_min,
            d_max,
            retrans[idx][retrans[idx].len() / 2],
            r_min,
            r_max,
            w_med,
            w[0],
            w[w.len() - 1],
        );
    }
    println!();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "bdp") {
        run_bdp_section();
        return;
    }
    if args.iter().any(|a| a == "burst") {
        run_burst_section();
        return;
    }
    if args.iter().any(|a| a == "slowstart") {
        run_slowstart_section();
        return;
    }
    if args.len() == 3 && args[1] == "--snapshot-child" {
        let n: usize = args[2].parse().expect("valid conn count");
        bench_snapshot_scale(n, 25);
        return;
    }
    if args.iter().any(|a| a == "netstack") {
        run_netstack_section();
        return;
    }
    if args.iter().any(|a| a == "accept") {
        run_accept_section();
        return;
    }

    println!("# rvisor-kernel-net Packages T2 & T8 Release Benchmark");
    println!(
        "Plain-data table bytes/conn (V1): {} B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)\n",
        TABLE_BYTES_PER_CONN_V1
    );

    let bulk_only = args.iter().any(|a| a == "bulk");
    println!("## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)");
    let (bulk_1500_sw, f_1500_sw) =
        bench_single_flow_bulk(false, ChecksumMode::Software, 64 * 1024 * 1024);
    let (bulk_1500_off, f_1500_off) =
        bench_single_flow_bulk(false, ChecksumMode::Offloaded, 64 * 1024 * 1024);
    let (bulk_gso_sw, f_gso_sw) =
        bench_single_flow_bulk(true, ChecksumMode::Software, 64 * 1024 * 1024);
    let (bulk_gso_off, f_gso_off) =
        bench_single_flow_bulk(true, ChecksumMode::Offloaded, 64 * 1024 * 1024);
    let (rtt_sw_p50, rtt_sw_p99) = bench_single_flow_rtt(ChecksumMode::Software, 5_000);
    let (rtt_off_p50, rtt_off_p99) = bench_single_flow_rtt(ChecksumMode::Offloaded, 5_000);

    println!(
        "| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|");
    println!(
        "| Software 64-bit csum | {:>8.2} | {:>10} | {:>8.2} | {:>8} | {:>6.3} | {:>6.3} |",
        bulk_1500_sw, f_1500_sw, bulk_gso_sw, f_gso_sw, rtt_sw_p50, rtt_sw_p99
    );
    println!(
        "| Offloaded csum | {:>8.2} | {:>10} | {:>8.2} | {:>8} | {:>6.3} | {:>6.3} |\n",
        bulk_1500_off, f_1500_off, bulk_gso_off, f_gso_off, rtt_off_p50, rtt_off_p99
    );
    if bulk_only {
        return;
    }

    println!("## 2. Multi-Core Scaling (32 Flow-Hash Shards, 1200 B Wire Frame Ingress + Recv)");
    println!(
        "| Flows | 1T Mpps (Gbps) | 2T Mpps (Gbps) | 4T Mpps (Gbps) | 8T Mpps (Gbps) | 16T Mpps (Gbps) | 32T Mpps (Gbps) | Peak Scaling |"
    );
    println!("|---:|---:|---:|---:|---:|---:|---:|---:|");
    for flows in [64usize, 256, 1024] {
        let mut results = Vec::new();
        for threads in [1usize, 2, 4, 8, 16, 32] {
            let pkts_per_thread = 200_000usize;
            results.push(bench_multicore_scaling(32, flows, threads, pkts_per_thread));
        }
        let peak = results.iter().map(|r| r.0).fold(0.0f64, f64::max);
        let scale = peak / results[0].0.max(0.001);
        println!(
            "| {:>5} | {:>6.2} ({:>5.1}) | {:>6.2} ({:>5.1}) | {:>6.2} ({:>5.1}) | {:>6.2} ({:>5.1}) | {:>6.2} ({:>5.1}) | {:>6.2} ({:>5.1}) | {:>6.2}x |",
            flows,
            results[0].0,
            results[0].1,
            results[1].0,
            results[1].1,
            results[2].0,
            results[2].1,
            results[3].0,
            results[3].1,
            results[4].0,
            results[4].1,
            results[5].0,
            results[5].1,
            scale,
        );
    }
    println!();

    println!(
        "## 3. Incremental Snapshot Pause & RSS Delta (Isolated Child Process per Scale, 256 KiB Lazy Cap/Dir, 4 KiB on 10% Conns)"
    );
    println!(
        "| Conns | Dirty Regime | RSS Delta | Dirty Pages | Bytes Copied | Extent Refs | p50 Pause | p99 Pause |"
    );
    println!("|---:|---|---:|---:|---:|---:|---:|---:|");
    let exe = std::env::current_exe().expect("current_exe");
    for n in [1_000usize, 10_000, 50_000] {
        let out = Command::new(&exe)
            .arg("--snapshot-child")
            .arg(n.to_string())
            .output()
            .expect("spawn snapshot child");
        assert!(out.status.success(), "snapshot child failed");
        print!("{}", String::from_utf8_lossy(&out.stdout));
    }
    println!();

    println!(
        "## 4. Egress Port-Block NAT Translation Throughput (1500 B TCP, Bidirectional Out+In)"
    );
    let (nat_sw_mpps, nat_sw_gbps) = bench_nat_throughput(false, 250_000);
    let (nat_off_mpps, nat_off_gbps) = bench_nat_throughput(true, 250_000);
    println!("| NAT Mode | Throughput (Mpps) | Line-Rate Equiv (Gbps) |");
    println!("|---|---:|---:|");
    println!(
        "| Software RFC 1624 incremental csum | {:>10.3} | {:>10.2} |",
        nat_sw_mpps, nat_sw_gbps
    );
    println!(
        "| TX csum offloaded + RX RFC 1624 | {:>10.3} | {:>10.2} |\n",
        nat_off_mpps, nat_off_gbps
    );

    println!(
        "## 5. M8 Chained Schema Upgrade Timing (V1->V2 Additive, V2->V3 Add-Then-Switch, V3->V2 Rollback)"
    );
    println!("| Conns | V1 -> V2 (p50) | V2 -> V3 (p50) | Rollback V3 -> V2 (p50) |");
    println!("|---:|---:|---:|---:|");
    for n in [10_000usize, 50_000] {
        bench_m8_upgrades(n, 7);
    }
    println!();

    run_netstack_section();
    run_bdp_section();
    run_burst_section();
}
