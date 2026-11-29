#![forbid(unsafe_code)]
#![recursion_limit = "256"]
#![allow(dead_code)]

//! Package T1 Empirical Network Stack Evaluation & Benchmark Harness.
//!
//! Benchmarks `smoltcp 0.14.0`, Fuchsia `netstack3-core 0.1.0`, and a custom
//! columnar plain-data, extent-buffered, flow-hash-sharded Rust TCP/IP prototype
//! against all six Package T1 kill criteria.

mod benches;
mod extent_buf;
mod ns3_harness;
mod smoltcp_harness;
mod table_stack;
mod wire;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 6 && args[1] == "--snapshot-only" {
        let candidate = &args[2];
        let num_conns: usize = args[3].parse().expect("num_conns");
        let buf_cap: usize = args[4].parse().expect("buf_cap");
        let runs: usize = args[5].parse().expect("runs");
        benches::run_isolated_snapshot_cli(candidate, num_conns, buf_cap, runs);
        return;
    }
    benches::run_all_benchmarks();
}

#[cfg(test)]
mod tests {
    use crate::benches::{bench_table_bulk, bench_table_multicore, bench_table_rtt};
    use crate::extent_buf::{ContiguousRingBuf, EXTENT_SIZE, ExtentRingBuf};
    use crate::ns3_harness::{
        bench_ns3_bulk, bench_ns3_multicore, bench_ns3_multicore_sharded, bench_ns3_rtt,
        bench_ns3_snapshot,
    };
    use crate::smoltcp_harness::{bench_smoltcp_bulk, bench_smoltcp_multicore, bench_smoltcp_rtt};
    use crate::table_stack::{
        ShardSnapshot, ShardedTableStack, TableImageSnapshot, TableShard, TableStackConfig,
        TcpState,
    };
    use crate::wire::{
        ChecksumMode, IpAddrBytes, TCP_ACK, TCP_RST, TcpOptions, parse_ip_tcp, write_ip_tcp,
    };

    #[test]
    fn wire_ipv4_and_ipv6_roundtrip_with_options_and_checksum() {
        let opts = TcpOptions {
            mss: Some(1448),
            window_scale: Some(7),
            sack_permitted: true,
            timestamp: Some((12345, 67890)),
            sack_blocks: [(1000, 2000), (3000, 4000), (0, 0), (0, 0)],
            sack_count: 2,
        };
        let mut frame = Vec::new();
        let src4 = IpAddrBytes::v4(10, 0, 0, 1);
        let dst4 = IpAddrBytes::v4(10, 0, 0, 2);
        write_ip_tcp(
            &mut frame,
            &src4,
            &dst4,
            44321,
            8080,
            0x1122_3344,
            0x5566_7788,
            TCP_ACK,
            4096,
            &opts,
            b"hello rvisor",
            ChecksumMode::Software,
        );
        let parsed = parse_ip_tcp(&frame, ChecksumMode::Software).expect("valid IPv4/TCP");
        assert_eq!(parsed.src_port, 44321);
        assert_eq!(parsed.dst_port, 8080);
        assert_eq!(parsed.seq, 0x1122_3344);
        assert_eq!(parsed.ack, 0x5566_7788);
        assert_eq!(parsed.options.mss, Some(1448));
        assert_eq!(parsed.options.window_scale, Some(7));
        assert!(parsed.options.sack_permitted);
        assert_eq!(parsed.options.timestamp, Some((12345, 67890)));
        assert_eq!(parsed.options.sack_count, 2);
        assert_eq!(parsed.options.sack_blocks[0], (1000, 2000));
        assert_eq!(parsed.payload, b"hello rvisor");

        // Corrupt one payload byte and verify software checksum rejects it.
        if let Some(b) = frame.last_mut() {
            *b ^= 0xFF;
        }
        assert!(parse_ip_tcp(&frame, ChecksumMode::Software).is_none());

        // IPv6 roundtrip
        let src6 = IpAddrBytes::v6([0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let dst6 = IpAddrBytes::v6([0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        write_ip_tcp(
            &mut frame,
            &src6,
            &dst6,
            50000,
            443,
            10,
            20,
            TCP_ACK,
            1024,
            &TcpOptions::default(),
            b"ipv6 payload",
            ChecksumMode::Software,
        );
        let p6 = parse_ip_tcp(&frame, ChecksumMode::Software).expect("valid IPv6/TCP");
        assert_eq!(p6.src_ip, src6);
        assert_eq!(p6.dst_ip, dst6);
        assert_eq!(p6.payload, b"ipv6 payload");
    }

    #[test]
    fn extent_ring_cow_zero_copy_snapshot_and_isolation() {
        let mut buf = ExtentRingBuf::new(256 * 1024);
        assert_eq!(
            buf.resident_bytes(),
            0,
            "lazy extent allocation starts at 0 bytes"
        );

        let data: Vec<u8> = (0..16384u32).map(|i| (i & 0xff) as u8).collect();
        assert_eq!(buf.write(&data), 16384);
        assert_eq!(buf.resident_extents(), 4);

        let snap = buf.snapshot_cow();
        assert_eq!(snap.extents.len(), 4);
        assert_eq!(buf.cow_copies(), 0);

        // Mutating 1 page triggers exactly 1 CoW page copy, leaving snapshot bytes untouched.
        buf.overwrite_in_place(EXTENT_SIZE, 0xFF);
        assert_eq!(buf.cow_copies(), 1);
        assert_eq!(snap.extents[0].as_slice()[0], 0);
        assert_eq!(snap.extents[0].as_slice()[1], 1);

        let mut out = vec![0u8; 16384];
        assert_eq!(buf.read(&mut out), 16384);
        assert!(out[..EXTENT_SIZE].iter().all(|&b| b == 0xFF));
        assert_eq!(&out[EXTENT_SIZE..], &data[EXTENT_SIZE..]);

        // Cross-check ContiguousRingBuf wrap-around semantics.
        let mut cb = ContiguousRingBuf::new(8192);
        assert_eq!(cb.write(&data[..6000]), 6000);
        let mut tmp = vec![0u8; 4000];
        assert_eq!(cb.read(&mut tmp), 4000);
        assert_eq!(cb.write(&data[6000..11000]), 5000);
        let snap_occ = cb.snapshot_occupied();
        assert_eq!(snap_occ.len(), 7000);
        assert_eq!(&snap_occ[..2000], &data[4000..6000]);
        assert_eq!(&snap_occ[2000..], &data[6000..11000]);
    }

    #[test]
    fn table_stack_handshake_data_half_close_paws_rst5961_and_simultaneous_open() {
        let cfg = TableStackConfig::default();
        let mut a = TableShard::with_capacity(8, cfg);
        let mut b = TableShard::with_capacity(8, cfg);
        let ip_a = IpAddrBytes::v4(10, 0, 0, 1);
        let ip_b = IpAddrBytes::v4(10, 0, 0, 2);

        // 1. Standard handshake + data + PAWS + RFC 5961 RST + half-close.
        let lh = b.listen(ip_b, 8080);
        let mut qa = Vec::new();
        let mut qb = Vec::new();
        let ch = a.connect(ip_a, 40000, ip_b, 8080, 10_000, &mut qa);
        for p in qa.drain(..) {
            b.process_packet(10_000, &p, &mut qb);
        }
        for p in qb.drain(..) {
            a.process_packet(20_000, &p, &mut qa);
        }
        for p in qa.drain(..) {
            b.process_packet(30_000, &p, &mut qb);
        }
        let sh = b.accept(lh).expect("server accepted");
        assert_eq!(a.state(ch), Some(TcpState::Established));
        assert_eq!(b.state(sh), Some(TcpState::Established));

        // Data transfer with software checksums + timestamps.
        assert_eq!(a.send(ch, b"rvisor table tcp"), 16);
        a.poll_tx(ch, 40_000, &mut qa);
        for p in qa.drain(..) {
            b.process_packet(40_000, &p, &mut qb);
        }
        let mut got = [0u8; 32];
        let n = b.recv(sh, &mut got);
        assert_eq!(&got[..n], b"rvisor table tcp");
        for p in qb.drain(..) {
            a.process_packet(50_000, &p, &mut qa);
        }

        // RFC 7323 PAWS: segment with stale TSval < ts_recent must be dropped.
        let hot_b = b.hot_row(sh).unwrap();
        let mut stale_pkt = Vec::new();
        write_ip_tcp(
            &mut stale_pkt,
            &ip_a,
            &ip_b,
            40000,
            8080,
            hot_b.rcv_nxt,
            hot_b.snd_nxt,
            TCP_ACK,
            4096,
            &TcpOptions {
                timestamp: Some((hot_b.ts_recent.wrapping_sub(5), 0)),
                ..Default::default()
            },
            b"stale",
            ChecksumMode::Software,
        );
        qb.clear();
        b.process_packet(60_000, &stale_pkt, &mut qb);
        assert_eq!(b.paws_drops, 1);
        assert_eq!(b.recv(sh, &mut got), 0);

        // RFC 5961 RST validation: in-window non-exact RST sends challenge ACK (does NOT close).
        let mut bad_rst = Vec::new();
        write_ip_tcp(
            &mut bad_rst,
            &ip_a,
            &ip_b,
            40000,
            8080,
            hot_b.rcv_nxt.wrapping_add(10),
            0,
            TCP_RST,
            0,
            &TcpOptions::default(),
            &[],
            ChecksumMode::Software,
        );
        qb.clear();
        b.process_packet(70_000, &bad_rst, &mut qb);
        assert_eq!(b.challenge_acks_sent, 1);
        assert_eq!(b.state(sh), Some(TcpState::Established));

        // Half-close: client sends FIN -> FinWait1 -> FinWait2, server -> CloseWait -> LastAck -> Closed.
        a.close_write(ch, 80_000, &mut qa);
        assert_eq!(a.state(ch), Some(TcpState::FinWait1));
        for p in qa.drain(..) {
            b.process_packet(80_000, &p, &mut qb);
        }
        assert_eq!(b.state(sh), Some(TcpState::CloseWait));
        for p in qb.drain(..) {
            a.process_packet(90_000, &p, &mut qa);
        }
        assert_eq!(a.state(ch), Some(TcpState::FinWait2));
        b.close_write(sh, 100_000, &mut qb);
        assert_eq!(b.state(sh), Some(TcpState::LastAck));
        for p in qb.drain(..) {
            a.process_packet(100_000, &p, &mut qa);
        }
        assert_eq!(a.state(ch), Some(TcpState::TimeWait));
        for p in qa.drain(..) {
            b.process_packet(110_000, &p, &mut qb);
        }
        assert_eq!(b.state(sh), Some(TcpState::Closed));

        // 2. Simultaneous open (RFC 9293): both send SYN before receiving peer's SYN.
        let mut s1 = TableShard::with_capacity(4, cfg);
        let mut s2 = TableShard::with_capacity(4, cfg);
        let mut q1 = Vec::new();
        let mut q2 = Vec::new();
        let h1 = s1.connect(ip_a, 50001, ip_b, 50002, 1_000, &mut q1);
        let h2 = s2.connect(ip_b, 50002, ip_a, 50001, 1_000, &mut q2);
        let syn1 = q1.pop().unwrap();
        let syn2 = q2.pop().unwrap();
        s1.process_packet(2_000, &syn2, &mut q1);
        s2.process_packet(2_000, &syn1, &mut q2);
        assert_eq!(s1.state(h1), Some(TcpState::SynReceived));
        assert_eq!(s2.state(h2), Some(TcpState::SynReceived));
        let sa1 = q1.pop().unwrap();
        let sa2 = q2.pop().unwrap();
        s1.process_packet(3_000, &sa2, &mut q1);
        s2.process_packet(3_000, &sa1, &mut q2);
        assert_eq!(s1.state(h1), Some(TcpState::Established));
        assert_eq!(s2.state(h2), Some(TcpState::Established));
    }

    #[test]
    fn dirty_column_snapshot_and_m8_schema_upgrade_rollback() {
        let mut shard = TableShard::with_capacity(512, TableStackConfig::default());
        let ip_a = IpAddrBytes::v4(10, 0, 0, 1);
        let ip_b = IpAddrBytes::v4(10, 0, 0, 2);
        for i in 0..512u16 {
            shard.insert_established(ip_a, 10000 + i, ip_b, 20000 + i, 100, 200, 65536);
        }
        shard.clear_all_dirty();
        // Touch only 10 rows in hot column (fits in 1 single 4 KiB page of hot column!).
        shard.touch_hot_rows(10, 1);
        let mut snap = ShardSnapshot::default();
        shard.snapshot_dirty(&mut snap);
        assert_eq!(snap.dirty_pages_total, 1);
        assert_eq!(snap.dirty_bytes_copied, 4096);

        // M8 chained upgrade: v1 -> v2 (additive) -> v3 (add-then-switch) -> rollback to v2.
        let mut img = TableImageSnapshot::capture_v1(&shard);
        img.upgrade_v1_to_v2_additive();
        assert_eq!(img.schema_epoch, 2);
        assert!(img.ecn_v2_present);
        img.upgrade_v2_to_v3_add_then_switch();
        assert_eq!(img.schema_epoch, 3);
        assert!(img.hot_v3_raw.is_some());
        img.rollback_v3_to_v2();
        assert_eq!(img.schema_epoch, 2);
        assert!(img.hot_v3_raw.is_none());
    }

    #[test]
    fn smoltcp_and_ns3_and_sharded_table_smoke() {
        let r_smol = bench_smoltcp_bulk(1500, 65536, 256 * 1024, ChecksumMode::Software);
        assert_eq!(r_smol.bytes_transferred, 256 * 1024);
        let r_smol_gso = bench_smoltcp_bulk(65535, 256 * 1024, 256 * 1024, ChecksumMode::Offloaded);
        assert_eq!(r_smol_gso.bytes_transferred, 256 * 1024);
        let r_smol_rtt = bench_smoltcp_rtt(1500, 65536, 50, ChecksumMode::Software);
        assert!(r_smol_rtt.p50_us > 0.0);

        let r_ns3 = bench_ns3_bulk(1500, 256 * 1024, 256 * 1024);
        assert_eq!(r_ns3.bytes_transferred, 256 * 1024);
        let r_ns3_gso = bench_ns3_bulk(65535, 256 * 1024, 256 * 1024);
        assert_eq!(r_ns3_gso.bytes_transferred, 256 * 1024);
        let r_ns3_rtt = bench_ns3_rtt(1500, 256 * 1024, 50);
        assert!(r_ns3_rtt.p50_us > 0.0);

        let r_tbl = bench_table_bulk(1500, 256 * 1024, 1024 * 1024, ChecksumMode::Software);
        assert_eq!(r_tbl.bytes_transferred, 1024 * 1024);
        let r_tbl_gso = bench_table_bulk(65535, 256 * 1024, 1024 * 1024, ChecksumMode::Offloaded);
        assert_eq!(r_tbl_gso.bytes_transferred, 1024 * 1024);
        let r_tbl_rtt = bench_table_rtt(1500, 256 * 1024, 50, ChecksumMode::Software);
        assert!(r_tbl_rtt.p50_us > 0.0);

        let mc_smol = bench_smoltcp_multicore(2, 16, 4, 200, 1400, ChecksumMode::Offloaded);
        assert!(mc_smol.packets_total > 0);
        let mc_ns3 = bench_ns3_multicore(2, 16, 100, 1400);
        assert!(mc_ns3.packets_total > 0);
        let mc_ns3_sh = bench_ns3_multicore_sharded(2, 16, 4, 100, 1400);
        assert!(mc_ns3_sh.packets_total > 0);
        let snap_ns3 = bench_ns3_snapshot(20, 4096, 2);
        assert_eq!(snap_ns3.connections, 20);
        let mc_tbl = bench_table_multicore(2, 16, 4, 200, 1400, ChecksumMode::Offloaded);
        assert!(mc_tbl.packets_total > 0);

        let st = ShardedTableStack::new(4, 16, TableStackConfig::default());
        assert_eq!(st.num_shards(), 4);
    }
}
