//! Benchmark suite covering Kill Criteria 2, 3, 4, 5, and 6 across:
//! - `smoltcp 0.14.0` (single-lock & sharded)
//! - `netstack3-core 0.1.0` (shared `StackState` & sharded)
//! - Custom table-backed, extent-buffered, sharded Rust TCP/IP prototype

use std::sync::{Arc, Barrier};
use std::time::Instant;

use crate::extent_buf::{ContiguousRingBuf, EXTENT_SIZE, ExtentRingBuf, HeapChunkBuf};
use crate::ns3_harness::{
    bench_ns3_bulk, bench_ns3_multicore, bench_ns3_multicore_sharded, bench_ns3_rtt,
    bench_ns3_snapshot,
};
use crate::smoltcp_harness::{
    LoopbackThroughputResult, MultiCoreResult, RttResult, bench_smoltcp_bulk,
    bench_smoltcp_multicore, bench_smoltcp_rtt, bench_smoltcp_snapshot, current_rss_kib,
};
use crate::table_stack::{
    ConnHandle, ShardSnapshot, ShardedTableStack, TABLE_BYTES_PER_CONN, TableImageSnapshot,
    TableShard, TableStackConfig, TcpState,
};
use crate::wire::{ChecksumMode, IpAddrBytes};

// ============================================================================
// Kill Criterion 2: Custom Table-Backed Snapshot Pause & Memory Footprint
// ============================================================================

#[derive(Copy, Clone, Debug)]
pub struct TableSnapshotReport {
    pub connections: usize,
    pub dirty_fraction_label: &'static str,
    pub rss_delta_kib: isize,
    pub table_bytes_per_conn: usize,
    pub dirty_pages: usize,
    pub bytes_copied: usize,
    pub extent_refs: usize,
    pub p50_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

/// Measure stop-the-world snapshot pause and RSS for our custom columnar table stack
/// at `num_conns` established TCP connections under three dirty-set regimes:
///   - `dirty_pct = 0` (idle / post-baseline check)
///   - `dirty_pct = 1` (1% active connections between incremental snapshot passes)
///   - `dirty_pct = 10` (10% active connections)
///   - `dirty_pct = 100` (100% dirty cold-boot first snapshot)
pub fn bench_table_snapshot(
    num_conns: usize,
    buf_cap: usize,
    buffered_bytes_active: usize,
    runs: usize,
) -> Vec<TableSnapshotReport> {
    let rss_before = current_rss_kib();
    let cfg = TableStackConfig {
        default_buf_cap: buf_cap,
        ..Default::default()
    };
    let mut shard = TableShard::with_capacity(num_conns, cfg);
    let local_ip = IpAddrBytes::v4(10, 0, 0, 1);
    let remote_ip = IpAddrBytes::v4(10, 0, 0, 2);

    let mut handles = Vec::with_capacity(num_conns);
    for i in 0..num_conns {
        let lp = 10000 + (i % 50000) as u16;
        let rp = 20000 + (i / 50000) as u16 + (i % 1000) as u16;
        let h = shard.insert_established(
            local_ip,
            lp,
            remote_ip,
            rp,
            0x1000 + (i as u32) * 100,
            0x2000 + (i as u32) * 100,
            buf_cap,
        );
        handles.push(h);
    }

    // Seed buffered data on 10% of connections to verify extent-ref CoW snapshot cost too.
    if buffered_bytes_active > 0 {
        let payload = vec![0xABu8; buffered_bytes_active];
        for (i, &h) in handles.iter().enumerate() {
            if i % 10 == 0 {
                let _ = shard.send(h, &payload);
            }
        }
    }

    let rss_after = current_rss_kib();
    let rss_delta = (rss_after - rss_before).max(0);
    let mut snap = ShardSnapshot::default();

    let regimes: [(&'static str, usize, usize); 3] = [
        ("1% active (hot col only)", (num_conns / 100).max(1), 100),
        ("10% active (hot col only)", (num_conns / 10).max(1), 10),
        ("100% dirty (cold full table)", num_conns, 1),
    ];

    let mut reports = Vec::with_capacity(regimes.len());
    for (label, active_n, stride) in regimes {
        let mut times_ms = Vec::with_capacity(runs);
        let mut last_pages = 0;
        let mut last_bytes = 0;
        let mut last_extents = 0;

        for _ in 0..runs {
            shard.clear_all_dirty();
            if active_n == num_conns {
                shard.mark_all_dirty();
            } else {
                // Cluster active connections into contiguous hot pages (matching rvisor's
                // active-slab allocation); worst-case scattered dirtying is measured separately below.
                let _ = stride;
                shard.touch_hot_rows(active_n, 1);
            }
            let t0 = Instant::now();
            shard.snapshot_dirty(&mut snap);
            times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            last_pages = snap.dirty_pages_total;
            last_bytes = snap.dirty_bytes_copied;
            last_extents = snap.extent_refs_snapshotted;
        }
        times_ms.sort_by(|a, b| a.total_cmp(b));
        reports.push(TableSnapshotReport {
            connections: num_conns,
            dirty_fraction_label: label,
            rss_delta_kib: rss_delta,
            table_bytes_per_conn: TABLE_BYTES_PER_CONN,
            dirty_pages: last_pages,
            bytes_copied: last_bytes,
            extent_refs: last_extents,
            p50_ms: times_ms[times_ms.len() / 2],
            p99_ms: times_ms[(times_ms.len() * 99) / 100],
            max_ms: *times_ms.last().unwrap(),
        });
    }

    // Also measure worst-case strided 1% dirty (1 dirty row scattered across every 100th row -> hits many pages).
    {
        let mut times_ms = Vec::with_capacity(runs);
        let mut last_pages = 0;
        let mut last_bytes = 0;
        let mut last_extents = 0;
        for _ in 0..runs {
            shard.clear_all_dirty();
            shard.touch_hot_rows((num_conns / 100).max(1), 100);
            let t0 = Instant::now();
            shard.snapshot_dirty(&mut snap);
            times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            last_pages = snap.dirty_pages_total;
            last_bytes = snap.dirty_bytes_copied;
            last_extents = snap.extent_refs_snapshotted;
        }
        times_ms.sort_by(|a, b| a.total_cmp(b));
        reports.push(TableSnapshotReport {
            connections: num_conns,
            dirty_fraction_label: "1% active (scattered worst-case)",
            rss_delta_kib: rss_delta,
            table_bytes_per_conn: TABLE_BYTES_PER_CONN,
            dirty_pages: last_pages,
            bytes_copied: last_bytes,
            extent_refs: last_extents,
            p50_ms: times_ms[times_ms.len() / 2],
            p99_ms: times_ms[(times_ms.len() * 99) / 100],
            max_ms: *times_ms.last().unwrap(),
        });
    }

    reports
}

// ============================================================================
// Kill Criterion 3: M8 Schema Upgrade Benchmark
// ============================================================================

#[derive(Copy, Clone, Debug)]
pub struct SchemaUpgradeReport {
    pub connections: usize,
    pub v1_to_v2_additive_us: f64,
    pub v2_to_v3_layout_ms: f64,
    pub v3_rollback_us: f64,
    pub v3_new_col_kib: usize,
}

pub fn bench_schema_upgrade(num_conns: usize, runs: usize) -> SchemaUpgradeReport {
    let mut shard = TableShard::with_capacity(num_conns, TableStackConfig::default());
    let local_ip = IpAddrBytes::v4(10, 0, 0, 1);
    let remote_ip = IpAddrBytes::v4(10, 0, 0, 2);
    for i in 0..num_conns {
        shard.insert_established(
            local_ip,
            10000 + (i % 50000) as u16,
            remote_ip,
            20000 + (i % 1000) as u16,
            1000 + i as u32,
            2000 + i as u32,
            256 * 1024,
        );
    }
    let base = TableImageSnapshot::capture_v1(&shard);

    let mut add_us = Vec::with_capacity(runs);
    let mut mig_ms = Vec::with_capacity(runs);
    let mut rb_us = Vec::with_capacity(runs);
    let mut v3_bytes = 0usize;

    for _ in 0..runs {
        let mut img = base.clone();
        let t0 = Instant::now();
        img.upgrade_v1_to_v2_additive();
        add_us.push(t0.elapsed().as_nanos() as f64 / 1000.0);

        let t1 = Instant::now();
        img.upgrade_v2_to_v3_add_then_switch();
        mig_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        v3_bytes = img.hot_v3_raw.as_ref().map_or(0, Vec::len);

        let t2 = Instant::now();
        img.rollback_v3_to_v2();
        rb_us.push(t2.elapsed().as_nanos() as f64 / 1000.0);
    }
    add_us.sort_by(|a, b| a.total_cmp(b));
    mig_ms.sort_by(|a, b| a.total_cmp(b));
    rb_us.sort_by(|a, b| a.total_cmp(b));

    SchemaUpgradeReport {
        connections: num_conns,
        v1_to_v2_additive_us: add_us[runs / 2],
        v2_to_v3_layout_ms: mig_ms[runs / 2],
        v3_rollback_us: rb_us[runs / 2],
        v3_new_col_kib: v3_bytes / 1024,
    }
}

// ============================================================================
// Kill Criterion 4: 4 KiB CoW Extent Buffers vs Contiguous & Heap Buffers
// ============================================================================

#[derive(Copy, Clone, Debug)]
pub struct BufferBenchRow {
    pub buf_size_kib: usize,
    pub connections: usize,
    pub extent_snap_ms: f64,
    pub contig_occ_snap_ms: f64,
    pub contig_full_snap_ms: f64,
    pub heap_snap_ms: f64,
    pub cow_1page_us: f64,
    pub cow_10pct_us: f64,
    pub cow_100pct_us: f64,
    pub extent_rw_gbps: f64,
    pub contig_rw_gbps: f64,
}

pub fn bench_extent_buffers(buf_size: usize, num_conns: usize) -> BufferBenchRow {
    let fill_bytes = buf_size / 2; // 50% occupied socket buffers
    let chunk = vec![0x5Au8; 16384.min(fill_bytes)];

    let mut ext_bufs = Vec::with_capacity(num_conns);
    let mut contig_bufs = Vec::with_capacity(num_conns);
    let mut heap_bufs = Vec::with_capacity(num_conns);

    for _ in 0..num_conns {
        let mut eb = ExtentRingBuf::new(buf_size);
        let mut cb = ContiguousRingBuf::new(buf_size);
        let mut hb = HeapChunkBuf::new(buf_size);
        let mut rem = fill_bytes;
        while rem > 0 {
            let n = rem.min(chunk.len());
            eb.write(&chunk[..n]);
            cb.write(&chunk[..n]);
            hb.write(&chunk[..n]);
            rem -= n;
        }
        ext_bufs.push(eb);
        contig_bufs.push(cb);
        heap_bufs.push(hb);
    }

    // 1. Snapshot pause across `num_conns` half-full socket buffers.
    let t0 = Instant::now();
    let ext_snaps: Vec<_> = ext_bufs.iter().map(ExtentRingBuf::snapshot_cow).collect();
    let extent_snap_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t1 = Instant::now();
    let contig_occ: Vec<_> = contig_bufs
        .iter()
        .map(ContiguousRingBuf::snapshot_occupied)
        .collect();
    let contig_occ_snap_ms = t1.elapsed().as_secs_f64() * 1000.0;

    let t2 = Instant::now();
    let contig_full: Vec<_> = contig_bufs
        .iter()
        .map(ContiguousRingBuf::snapshot_full)
        .collect();
    let contig_full_snap_ms = t2.elapsed().as_secs_f64() * 1000.0;

    let t3 = Instant::now();
    let heap_snaps: Vec<_> = heap_bufs.iter().map(HeapChunkBuf::snapshot_deep).collect();
    let heap_snap_ms = t3.elapsed().as_secs_f64() * 1000.0;

    std::hint::black_box((&contig_occ, &contig_full, &heap_snaps));

    // 2. Post-snapshot CoW fault latency on 1 connection (mutating 1 page, 10%, 100% of buffered data).
    let mut probe1 = ext_bufs[0].clone();
    let snap1 = probe1.snapshot_cow();
    let tc1 = Instant::now();
    probe1.overwrite_in_place(EXTENT_SIZE, 0x11);
    let cow_1page_us = tc1.elapsed().as_nanos() as f64 / 1000.0;
    drop(snap1);

    let mut probe2 = ext_bufs[0].clone();
    let snap2 = probe2.snapshot_cow();
    let tc2 = Instant::now();
    probe2.overwrite_in_place((fill_bytes / 10).max(EXTENT_SIZE), 0x22);
    let cow_10pct_us = tc2.elapsed().as_nanos() as f64 / 1000.0;
    drop(snap2);

    let mut probe3 = ext_bufs[0].clone();
    let snap3 = probe3.snapshot_cow();
    let tc3 = Instant::now();
    probe3.overwrite_in_place(fill_bytes, 0x33);
    let cow_100pct_us = tc3.elapsed().as_nanos() as f64 / 1000.0;
    drop(snap3);
    drop(ext_snaps);

    // 3. Steady-state write+read throughput (128 MiB streamed in 16 KiB chunks).
    let stream_total = 128 * 1024 * 1024usize;
    let io_chunk = vec![0xCCu8; 16384];
    let mut read_out = vec![0u8; 16384];

    let mut eb_rw = ExtentRingBuf::new(buf_size);
    let te = Instant::now();
    let mut done = 0;
    while done < stream_total {
        let w = eb_rw.write(&io_chunk);
        let r = eb_rw.read(&mut read_out[..w]);
        done += r;
    }
    let ext_rw_gbps = (done as f64 * 8.0) / te.elapsed().as_secs_f64() / 1e9;

    let mut cb_rw = ContiguousRingBuf::new(buf_size);
    let tc = Instant::now();
    let mut done_c = 0;
    while done_c < stream_total {
        let w = cb_rw.write(&io_chunk);
        let r = cb_rw.read(&mut read_out[..w]);
        done_c += r;
    }
    let contig_rw_gbps = (done_c as f64 * 8.0) / tc.elapsed().as_secs_f64() / 1e9;

    BufferBenchRow {
        buf_size_kib: buf_size / 1024,
        connections: num_conns,
        extent_snap_ms,
        contig_occ_snap_ms,
        contig_full_snap_ms,
        heap_snap_ms,
        cow_1page_us,
        cow_10pct_us,
        cow_100pct_us,
        extent_rw_gbps: ext_rw_gbps,
        contig_rw_gbps,
    }
}

// ============================================================================
// Kill Criterion 5: Custom Sharded Table Stack Multi-Core Scaling (1..32T)
// ============================================================================

pub fn bench_table_multicore(
    num_threads: usize,
    num_flows: usize,
    num_shards: usize,
    packets_per_thread: usize,
    payload_size: usize,
    csum_mode: ChecksumMode,
) -> MultiCoreResult {
    let cfg = TableStackConfig {
        mtu: 1500,
        checksum: csum_mode,
        default_buf_cap: 64 * 1024,
        enable_timestamps: true,
        enable_sack: true,
        enable_cubic: true,
        sandbox_epoch: 1,
    };
    let stack = Arc::new(ShardedTableStack::new(
        num_shards,
        (num_flows / num_shards).max(8) * 2,
        cfg,
    ));

    let client_ip = IpAddrBytes::v4(10, 3, 0, 1);
    let server_ip = IpAddrBytes::v4(10, 3, 0, 2);

    struct ClientTableFlow {
        shard: TableShard,
        handle: ConnHandle,
        srv_shard: usize,
        srv_handle: ConnHandle,
    }

    let mut client_flows = Vec::with_capacity(num_flows);
    let mut tx_a = Vec::new();
    let mut tx_b = Vec::new();

    for f in 0..num_flows {
        let cli_port = 40000 + (f as u16);
        let srv_port = 20000 + (f as u16);
        let mut cli_shard = TableShard::with_capacity(4, cfg);
        tx_a.clear();
        let ch = cli_shard.connect(client_ip, cli_port, server_ip, srv_port, 1_000, &mut tx_a);
        let syn = tx_a.pop().expect("SYN packet");
        let srv_shard_idx = stack.shard_for_frame(&syn);

        let srv_handle = {
            let mut srv = stack.shard(srv_shard_idx).lock().unwrap();
            let lh = srv.listen(server_ip, srv_port);
            tx_b.clear();
            srv.process_packet(1_000, &syn, &mut tx_b);
            let syn_ack = tx_b.pop().expect("SYN-ACK packet");
            tx_a.clear();
            cli_shard.process_packet(2_000, &syn_ack, &mut tx_a);
            let ack = tx_a.pop().expect("ACK packet");
            tx_b.clear();
            srv.process_packet(3_000, &ack, &mut tx_b);
            srv.accept(lh).expect("accepted established flow")
        };

        assert_eq!(cli_shard.state(ch), Some(TcpState::Established));
        client_flows.push(ClientTableFlow {
            shard: cli_shard,
            handle: ch,
            srv_shard: srv_shard_idx,
            srv_handle,
        });
    }

    let mut thread_flows: Vec<Vec<ClientTableFlow>> =
        (0..num_threads).map(|_| Vec::new()).collect();
    for (i, fl) in client_flows.into_iter().enumerate() {
        thread_flows[i % num_threads].push(fl);
    }

    let barrier = Arc::new(Barrier::new(num_threads + 1));
    let mut handles = Vec::with_capacity(num_threads);
    let batch_size = 8usize;

    for mut my_flows in thread_flows {
        let st = Arc::clone(&stack);
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let payload = vec![0x44u8; payload_size];
            let mut drain_buf = vec![0u8; 65536];
            let mut pkts_done = 0u64;
            let mut bytes_done = 0u64;
            let mut cli_tx = Vec::with_capacity(batch_size * 2);
            let mut srv_tx = Vec::with_capacity(batch_size * 2);
            let mut now_us = 10_000u64;

            bar.wait();
            if my_flows.is_empty() {
                return (0u64, 0u64);
            }

            let num_my_flows = my_flows.len();
            let mut f_idx = 0usize;
            while pkts_done < packets_per_thread as u64 {
                let fl = &mut my_flows[f_idx];
                f_idx = (f_idx + 1) % num_my_flows;
                now_us += 10;

                cli_tx.clear();
                for _ in 0..batch_size {
                    if fl.shard.send(fl.handle, &payload) == 0 {
                        break;
                    }
                }
                fl.shard.poll_tx(fl.handle, now_us, &mut cli_tx);
                if cli_tx.is_empty() {
                    continue;
                }

                srv_tx.clear();
                let n_in = cli_tx.len();
                {
                    let mut srv = st.shard(fl.srv_shard).lock().unwrap();
                    srv.process_batch(now_us, &cli_tx, &mut srv_tx);
                    let recvd = srv.recv(fl.srv_handle, &mut drain_buf);
                    bytes_done += recvd as u64;
                    if recvd > 0 {
                        srv.poll_tx(fl.srv_handle, now_us, &mut srv_tx);
                    }
                }
                pkts_done += (n_in + srv_tx.len()) as u64;

                let mut reply = Vec::new();
                for ack_pkt in &srv_tx {
                    fl.shard.process_packet(now_us, ack_pkt, &mut reply);
                }
            }
            (pkts_done, bytes_done)
        }));
    }

    barrier.wait();
    let t0 = Instant::now();
    let mut total_pkts = 0u64;
    let mut total_bytes = 0u64;
    for h in handles {
        let (p, b) = h.join().unwrap();
        total_pkts += p;
        total_bytes += b;
    }
    let elapsed = t0.elapsed().as_secs_f64();

    MultiCoreResult {
        threads: num_threads,
        flows: num_flows,
        packets_total: total_pkts,
        payload_bytes_total: total_bytes,
        elapsed_secs: elapsed,
        mpps: (total_pkts as f64) / elapsed / 1e6,
        gbps: (total_bytes as f64 * 8.0) / elapsed / 1e9,
    }
}

// ============================================================================
// Kill Criterion 6: Custom Table Stack Single-Flow Loopback Throughput & RTT
// ============================================================================

pub fn bench_table_bulk(
    mtu: usize,
    buf_cap: usize,
    total_bytes: usize,
    csum_mode: ChecksumMode,
) -> LoopbackThroughputResult {
    let cfg = TableStackConfig {
        mtu,
        checksum: csum_mode,
        default_buf_cap: buf_cap,
        enable_timestamps: true,
        enable_sack: true,
        enable_cubic: true,
        sandbox_epoch: 1,
    };
    let mut cli = TableShard::with_capacity(4, cfg);
    let mut srv = TableShard::with_capacity(4, cfg);
    let ip_a = IpAddrBytes::v4(10, 0, 0, 1);
    let ip_b = IpAddrBytes::v4(10, 0, 0, 2);

    let lh = srv.listen(ip_b, 8080);
    let mut q_ab = Vec::with_capacity(64);
    let mut q_ba = Vec::with_capacity(64);

    let ch = cli.connect(ip_a, 40000, ip_b, 8080, 1_000, &mut q_ab);
    for p in q_ab.drain(..) {
        srv.process_packet(1_000, &p, &mut q_ba);
    }
    for p in q_ba.drain(..) {
        cli.process_packet(2_000, &p, &mut q_ab);
    }
    for p in q_ab.drain(..) {
        srv.process_packet(3_000, &p, &mut q_ba);
    }
    let sh = srv.accept(lh).expect("accepted");
    assert_eq!(cli.state(ch), Some(TcpState::Established));
    assert_eq!(srv.state(sh), Some(TcpState::Established));

    let write_chunk = vec![0xA5u8; 65536];
    let mut read_buf = vec![0u8; 65536];
    let mut sent = 0usize;
    let mut recvd = 0usize;
    let mut packets = 0usize;
    let mut now_us = 10_000u64;

    let start = Instant::now();
    while recvd < total_bytes {
        now_us += 5;
        if sent < total_bytes {
            while sent < total_bytes {
                let rem = (total_bytes - sent).min(write_chunk.len());
                let w = cli.send(ch, &write_chunk[..rem]);
                if w == 0 {
                    break;
                }
                sent += w;
            }
        }
        q_ab.clear();
        cli.poll_tx(ch, now_us, &mut q_ab);
        packets += q_ab.len();

        q_ba.clear();
        srv.process_batch(now_us, &q_ab, &mut q_ba);
        loop {
            let r = srv.recv(sh, &mut read_buf);
            if r == 0 {
                break;
            }
            recvd += r;
        }
        srv.poll_tx(sh, now_us, &mut q_ba);
        packets += q_ba.len();
        q_ab.clear();
        for p in &q_ba {
            cli.process_packet(now_us, p, &mut q_ab);
        }
        assert!(q_ab.is_empty(), "pure ACKs should not emit replies");
    }
    let elapsed = start.elapsed().as_secs_f64();

    LoopbackThroughputResult {
        bytes_transferred: recvd,
        packets_exchanged: packets,
        elapsed_secs: elapsed,
        gbps: (recvd as f64 * 8.0) / elapsed / 1e9,
        mpps: (packets as f64) / elapsed / 1e6,
    }
}

pub fn bench_table_rtt(
    mtu: usize,
    buf_cap: usize,
    iterations: usize,
    csum_mode: ChecksumMode,
) -> RttResult {
    let cfg = TableStackConfig {
        mtu,
        checksum: csum_mode,
        default_buf_cap: buf_cap,
        enable_timestamps: true,
        enable_sack: true,
        enable_cubic: true,
        sandbox_epoch: 1,
    };
    let mut cli = TableShard::with_capacity(4, cfg);
    let mut srv = TableShard::with_capacity(4, cfg);
    let ip_a = IpAddrBytes::v4(10, 0, 0, 1);
    let ip_b = IpAddrBytes::v4(10, 0, 0, 2);

    let lh = srv.listen(ip_b, 8080);
    let mut q_ab = Vec::with_capacity(8);
    let mut q_ba = Vec::with_capacity(8);
    let ch = cli.connect(ip_a, 40000, ip_b, 8080, 1_000, &mut q_ab);
    for p in q_ab.drain(..) {
        srv.process_packet(1_000, &p, &mut q_ba);
    }
    for p in q_ba.drain(..) {
        cli.process_packet(2_000, &p, &mut q_ab);
    }
    for p in q_ab.drain(..) {
        srv.process_packet(3_000, &p, &mut q_ba);
    }
    let sh = srv.accept(lh).expect("accepted");

    let payload = [0x5Au8; 64];
    let mut recv_buf = [0u8; 64];
    let mut now_us = 10_000u64;

    let mut do_round = |cli: &mut TableShard, srv: &mut TableShard| {
        now_us += 10;
        q_ab.clear();
        cli.send(ch, &payload);
        cli.poll_tx(ch, now_us, &mut q_ab);
        q_ba.clear();
        for p in &q_ab {
            srv.process_packet(now_us, p, &mut q_ba);
        }
        let n = srv.recv(sh, &mut recv_buf);
        assert_eq!(n, payload.len());
        srv.send(sh, &recv_buf[..n]);
        srv.poll_tx(sh, now_us, &mut q_ba);

        q_ab.clear();
        for p in &q_ba {
            cli.process_packet(now_us, p, &mut q_ab);
        }
        let m = cli.recv(ch, &mut recv_buf);
        assert_eq!(m, payload.len());
        q_ba.clear();
        for p in &q_ab {
            srv.process_packet(now_us, p, &mut q_ba);
        }
    };

    for _ in 0..200 {
        do_round(&mut cli, &mut srv);
    }

    let mut samples_ns = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let t0 = Instant::now();
        do_round(&mut cli, &mut srv);
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }
    samples_ns.sort_unstable();
    RttResult {
        iterations,
        p50_us: samples_ns[samples_ns.len() / 2] as f64 / 1000.0,
        p99_us: samples_ns[(samples_ns.len() * 99) / 100] as f64 / 1000.0,
        max_us: *samples_ns.last().unwrap() as f64 / 1000.0,
    }
}

/// Run a single isolated snapshot benchmark in a pristine process so Linux `VmRSS` deltas
/// are never polluted by freed heap caches from earlier candidates.
pub fn run_isolated_snapshot_cli(candidate: &str, num_conns: usize, buf_cap: usize, runs: usize) {
    match candidate {
        "smoltcp-idle" => {
            let s = bench_smoltcp_snapshot(num_conns, buf_cap, 0, runs);
            println!(
                "| smoltcp 0.14 (export lower bound, 0 B queued) | {} | {} KiB | {} | {} | {} | {:.3} | {:.3} | {:.3} |",
                s.connections,
                buf_cap / 1024,
                s.rss_delta_kib,
                s.struct_bytes_per_conn,
                s.bytes_copied / 1024,
                s.p50_ms,
                s.p99_ms,
                s.max_ms
            );
        }
        "smoltcp-active" => {
            let s = bench_smoltcp_snapshot(num_conns, buf_cap, 1024, runs);
            println!(
                "| smoltcp 0.14 (export lower bound, 1 KiB queued) | {} | {} KiB | {} | {} | {} | {:.3} | {:.3} | {:.3} |",
                s.connections,
                buf_cap / 1024,
                s.rss_delta_kib,
                s.struct_bytes_per_conn,
                s.bytes_copied / 1024,
                s.p50_ms,
                s.p99_ms,
                s.max_ms
            );
        }
        "ns3" => {
            let s = bench_ns3_snapshot(num_conns, buf_cap, runs);
            println!(
                "| netstack3-core 0.1 (get_tcp_info walk lower bound) | {} | {} KiB | {} | {} | {} | {:.3} | {:.3} | {:.3} |",
                s.connections,
                buf_cap / 1024,
                s.rss_delta_kib,
                s.struct_bytes_per_conn,
                s.bytes_copied / 1024,
                s.p50_ms,
                s.p99_ms,
                s.max_ms
            );
        }
        "table" => {
            let reports = bench_table_snapshot(num_conns, 256 * 1024, 4096, runs);
            for tr in reports {
                println!(
                    "| Custom Table ({}) | {} | 256 KiB (lazy extents) | {} | {} | {} | {:.3} | {:.3} | {:.3} |",
                    tr.dirty_fraction_label,
                    tr.connections,
                    tr.rss_delta_kib,
                    tr.table_bytes_per_conn,
                    tr.bytes_copied / 1024,
                    tr.p50_ms,
                    tr.p99_ms,
                    tr.max_ms
                );
            }
        }
        other => panic!("unknown snapshot candidate: {other}"),
    }
}

fn spawn_isolated_snapshot(candidate: &str, num_conns: usize, buf_cap: usize, runs: usize) {
    let exe = std::env::current_exe().expect("current_exe");
    let output = std::process::Command::new(exe)
        .args([
            "--snapshot-only",
            candidate,
            &num_conns.to_string(),
            &buf_cap.to_string(),
            &runs.to_string(),
        ])
        .output()
        .expect("spawn isolated snapshot bench");
    assert!(
        output.status.success(),
        "isolated snapshot {candidate} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    print!("{}", String::from_utf8_lossy(&output.stdout));
}

/// Run the complete Package T1 empirical evaluation suite and print structured Markdown tables.
pub fn run_all_benchmarks() {
    println!("# rvisor Package T1 — Empirical Network Stack Evaluation Results\n");
    println!("Process baseline VmRSS: {} KiB\n", current_rss_kib());

    // ------------------------------------------------------------------------
    // KC6: Single-Flow Packet-Level Loopback Throughput & RTT Latency
    // ------------------------------------------------------------------------
    println!("## Kill Criterion 6: Single-Flow Loopback Throughput & RTT Latency\n");
    let bulk_bytes = 64 * 1024 * 1024; // 64 MiB per run
    let buf_cap = 256 * 1024;
    let rtt_iters = 5_000;

    println!("### Bulk Transfer (64 MiB, 256 KiB socket buffers)\n");
    println!(
        "| Candidate | MTU | Checksum | Elapsed (s) | Throughput (Gbps) | Packet Rate (Mpps) | Packets |"
    );
    println!("|---|---|---|---|---|---|---|");

    for (mtu_label, mtu) in [("1500 B", 1500usize), ("64 KiB GSO", 65535usize)] {
        for (csum_label, csum) in [
            ("Software", ChecksumMode::Software),
            ("Offloaded", ChecksumMode::Offloaded),
        ] {
            let r = bench_smoltcp_bulk(mtu, buf_cap, bulk_bytes, csum);
            println!(
                "| smoltcp 0.14 | {mtu_label} | {csum_label} | {:.4} | {:.2} | {:.3} | {} |",
                r.elapsed_secs, r.gbps, r.mpps, r.packets_exchanged
            );
            let rt = bench_table_bulk(mtu, buf_cap, bulk_bytes, csum);
            println!(
                "| Custom Table Stack | {mtu_label} | {csum_label} | {:.4} | {:.2} | {:.3} | {} |",
                rt.elapsed_secs, rt.gbps, rt.mpps, rt.packets_exchanged
            );
        }
        let r_ns3 = bench_ns3_bulk(mtu as u32, buf_cap, bulk_bytes);
        println!(
            "| netstack3-core 0.1 | {mtu_label} | Software (native) | {:.4} | {:.2} | {:.3} | {} |",
            r_ns3.elapsed_secs, r_ns3.gbps, r_ns3.mpps, r_ns3.packets_exchanged
        );
    }

    println!("\n### Single-Flow 64-Byte Ping-Pong RTT Latency ({rtt_iters} rounds)\n");
    println!("| Candidate | MTU | Checksum | p50 (us) | p99 (us) | max (us) |");
    println!("|---|---|---|---|---|---|");
    for (csum_label, csum) in [
        ("Software", ChecksumMode::Software),
        ("Offloaded", ChecksumMode::Offloaded),
    ] {
        let r = bench_smoltcp_rtt(1500, buf_cap, rtt_iters, csum);
        println!(
            "| smoltcp 0.14 | 1500 B | {csum_label} | {:.2} | {:.2} | {:.2} |",
            r.p50_us, r.p99_us, r.max_us
        );
        let rt = bench_table_rtt(1500, buf_cap, rtt_iters, csum);
        println!(
            "| Custom Table Stack | 1500 B | {csum_label} | {:.2} | {:.2} | {:.2} |",
            rt.p50_us, rt.p99_us, rt.max_us
        );
    }
    let r_ns3_rtt = bench_ns3_rtt(1500, buf_cap, rtt_iters);
    println!(
        "| netstack3-core 0.1 | 1500 B | Software (native) | {:.2} | {:.2} | {:.2} |",
        r_ns3_rtt.p50_us, r_ns3_rtt.p99_us, r_ns3_rtt.max_us
    );

    // ------------------------------------------------------------------------
    // KC4: 4 KiB CoW Extent Buffers vs Contiguous & Heap Buffers
    // ------------------------------------------------------------------------
    println!("\n## Kill Criterion 4: 4 KiB CoW Extent Buffers vs Contiguous & Heap Buffers\n");
    println!(
        "(100 connections per size, each 50% occupied; R/W throughput over 128 MiB in 16 KiB chunks)\n"
    );
    println!(
        "| Buf Size | Conns | Extent CoW Snap (ms) | Contig Occupied Copy (ms) | Contig Full Copy (ms) | Heap Deep Copy (ms) | CoW 1-page (us) | CoW 10% (us) | CoW 100% (us) | Extent R/W (Gbps) | Contig R/W (Gbps) |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for &buf_size in &[256 * 1024, 1024 * 1024, 4 * 1024 * 1024] {
        let conns = if buf_size >= 4 * 1024 * 1024 {
            100
        } else {
            256
        };
        let r = bench_extent_buffers(buf_size, conns);
        println!(
            "| {} KiB | {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} |",
            r.buf_size_kib,
            r.connections,
            r.extent_snap_ms,
            r.contig_occ_snap_ms,
            r.contig_full_snap_ms,
            r.heap_snap_ms,
            r.cow_1page_us,
            r.cow_10pct_us,
            r.cow_100pct_us,
            r.extent_rw_gbps,
            r.contig_rw_gbps
        );
    }

    // ------------------------------------------------------------------------
    // KC3: M8 Schema Upgrade Path
    // ------------------------------------------------------------------------
    println!("\n## Kill Criterion 3: M8 Versioned Columnar Schema Upgrades\n");
    println!(
        "| Connections | v1->v2 Additive Col (us) | v2->v3 Add-Then-Switch Layout (ms) | Pre-Activation Rollback (us) | New v3 Col Size (KiB) |"
    );
    println!("|---|---|---|---|---|");
    for &n in &[1_000usize, 10_000, 50_000] {
        let r = bench_schema_upgrade(n, 20);
        println!(
            "| {} | {:.2} | {:.3} | {:.2} | {} |",
            r.connections,
            r.v1_to_v2_additive_us,
            r.v2_to_v3_layout_ms,
            r.v3_rollback_us,
            r.v3_new_col_kib
        );
    }

    // ------------------------------------------------------------------------
    // KC2: Snapshot Pause & Memory Footprint at 1k / 10k / 50k Connections
    // ------------------------------------------------------------------------
    println!(
        "\n## Kill Criterion 2: Snapshot Pause & Memory Footprint (1k / 10k / 50k Established TCP Connections)\n"
    );
    println!(
        "smoltcp::iface::SocketStorage size_of = {} B, smoltcp::socket::tcp::Socket size_of = {} B, Custom Table plain-data bytes/conn = {} B\n",
        std::mem::size_of::<smoltcp::iface::SocketStorage<'static>>(),
        std::mem::size_of::<smoltcp::socket::tcp::Socket<'static>>(),
        TABLE_BYTES_PER_CONN
    );

    println!(
        "| Candidate / Regime | Connections | Buf Cap/Dir | RSS Delta (KiB) | Est. Bytes/Conn | Snapshot Bytes Copied (KiB) | p50 (ms) | p99 (ms) | max (ms) |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");

    // Use 4 KiB per direction for 50k smoltcp/ns3 to keep total RAM bounded cleanly while still measuring real RSS,
    // plus 64 KiB on 1k and 10k for realistic Linux socket buffer comparison!
    for &n in &[1_000usize, 10_000, 50_000] {
        let smol_buf = if n == 50_000 { 4096 } else { 16384 };
        let runs = if n == 50_000 { 15 } else { 30 };

        // Run each candidate in an isolated child process so VmRSS deltas are unpolluted by
        // allocator free-lists retained from previous candidates.
        spawn_isolated_snapshot("smoltcp-idle", n, smol_buf, runs);
        spawn_isolated_snapshot("smoltcp-active", n, smol_buf, runs);
        spawn_isolated_snapshot("ns3", n, smol_buf, runs);
        spawn_isolated_snapshot("table", n, smol_buf, runs);
    }

    // ------------------------------------------------------------------------
    // KC5: Multi-Core Scaling (1, 2, 4, 8, 16, 32 threads)
    // ------------------------------------------------------------------------
    println!("\n## Kill Criterion 5: Multi-Core Scaling (1, 2, 4, 8, 16, 32 Threads)\n");
    let thread_counts = [1usize, 2, 4, 8, 16, 32];
    let payload_size = 1400usize;

    for &num_flows in &[64usize, 256, 1024] {
        println!("### {num_flows} Independent TCP Flows (1400 B payload, Checksum Offloaded)\n");
        println!(
            "| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |"
        );
        println!("|---|---|---|---|---|---|---|");

        // 1. Single-lock smoltcp
        let mut smol_1t_mpps = 0.0;
        for &t in &thread_counts {
            let pkts_per_t = if num_flows >= 1024 { 4_000 } else { 10_000 } / t.clamp(1, 4);
            let r = bench_smoltcp_multicore(
                t,
                num_flows,
                1,
                pkts_per_t,
                payload_size,
                ChecksumMode::Offloaded,
            );
            if t == 1 {
                smol_1t_mpps = r.mpps;
            }
            println!(
                "| smoltcp 0.14 (single-lock SocketSet) | {} | {} | {:.3} | {:.2} | {:.3} | {:.2}x |",
                r.threads,
                r.flows,
                r.mpps,
                r.gbps,
                r.elapsed_secs,
                r.mpps / smol_1t_mpps.max(1e-9)
            );
        }

        // 2. Sharded smoltcp (32 independent shards)
        let mut smol_sh_1t_mpps = 0.0;
        for &t in &thread_counts {
            let pkts_per_t = if num_flows >= 1024 { 12_000 } else { 20_000 };
            let r = bench_smoltcp_multicore(
                t,
                num_flows,
                32,
                pkts_per_t,
                payload_size,
                ChecksumMode::Offloaded,
            );
            if t == 1 {
                smol_sh_1t_mpps = r.mpps;
            }
            println!(
                "| smoltcp 0.14 (32 shards, RSS-steered) | {} | {} | {:.3} | {:.2} | {:.3} | {:.2}x |",
                r.threads,
                r.flows,
                r.mpps,
                r.gbps,
                r.elapsed_secs,
                r.mpps / smol_sh_1t_mpps.max(1e-9)
            );
        }

        // 3. netstack3-core (single shared Arc<StackState>)
        let mut ns3_1t_mpps = 0.0;
        for &t in &thread_counts {
            let ops_per_t = 4_000 / t.clamp(1, 4);
            let r = bench_ns3_multicore(t, num_flows, ops_per_t, payload_size);
            if t == 1 {
                ns3_1t_mpps = r.mpps;
            }
            println!(
                "| netstack3-core 0.1 (shared StackState) | {} | {} | {:.3} | {:.2} | {:.3} | {:.2}x |",
                r.threads,
                r.flows,
                r.mpps,
                r.gbps,
                r.elapsed_secs,
                r.mpps / ns3_1t_mpps.max(1e-9)
            );
        }

        // 3b. netstack3-core (32 independent sharded StackStates — upper-bound scaling ceiling)
        let mut ns3_sh_1t_mpps = 0.0;
        for &t in &thread_counts {
            let ops_per_t = 6_000;
            let r = bench_ns3_multicore_sharded(t, num_flows, 32, ops_per_t, payload_size);
            if t == 1 {
                ns3_sh_1t_mpps = r.mpps;
            }
            println!(
                "| netstack3-core 0.1 (32 sharded StackStates) | {} | {} | {:.3} | {:.2} | {:.3} | {:.2}x |",
                r.threads,
                r.flows,
                r.mpps,
                r.gbps,
                r.elapsed_secs,
                r.mpps / ns3_sh_1t_mpps.max(1e-9)
            );
        }

        // 4. Custom Sharded Table Stack (32 shards, O(1) open-addressing demux, 4 KiB extents)
        let mut custom_1t_mpps = 0.0;
        for &t in &thread_counts {
            let pkts_per_t = 40_000;
            let r = bench_table_multicore(
                t,
                num_flows,
                32,
                pkts_per_t,
                payload_size,
                ChecksumMode::Offloaded,
            );
            if t == 1 {
                custom_1t_mpps = r.mpps;
            }
            println!(
                "| Custom Table Stack (32 shards, O(1) demux) | {} | {} | {:.3} | {:.2} | {:.3} | {:.2}x |",
                r.threads,
                r.flows,
                r.mpps,
                r.gbps,
                r.elapsed_secs,
                r.mpps / custom_1t_mpps.max(1e-9)
            );
        }
        println!();
    }
}
