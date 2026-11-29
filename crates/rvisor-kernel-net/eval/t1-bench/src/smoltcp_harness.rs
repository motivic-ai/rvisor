//! Real `smoltcp 0.14.0` evaluation harness for Kill Criteria 2, 5, and 6.
//!
//! Includes:
//! - In-memory IP-medium `smoltcp::phy::Device` with configurable MTU (1500 B / 65535 B)
//!   and configurable checksum offload (`ChecksumCapabilities`).
//! - Single-flow loopback throughput & RTT latency benchmarks.
//! - 1k / 10k / 50k established TCP connection memory footprint and lower-bound state
//!   extraction/serialization snapshot pause benchmark.
//! - Multi-core scaling benchmarks (1..32 threads) comparing single-lock `SocketSet`
//!   vs RSS-sharded `smoltcp` instances.

use std::collections::VecDeque;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Instant;

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{self, CongestionControl, SocketBuffer};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint};

use crate::wire::{ChecksumMode, flow_hash_from_frame};

/// In-memory queue-backed IP device for `smoltcp`.
pub struct MemIpDevice {
    pub rx: VecDeque<Vec<u8>>,
    pub tx: VecDeque<Vec<u8>>,
    mtu: usize,
    checksum: ChecksumCapabilities,
}

impl MemIpDevice {
    pub fn new(mtu: usize, csum_mode: ChecksumMode) -> Self {
        let checksum = match csum_mode {
            ChecksumMode::Software => ChecksumCapabilities::default(),
            ChecksumMode::Offloaded => ChecksumCapabilities::ignored(),
        };
        Self {
            rx: VecDeque::with_capacity(256),
            tx: VecDeque::with_capacity(256),
            mtu,
            checksum,
        }
    }
}

pub struct MemRxToken(Vec<u8>);

impl RxToken for MemRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

pub struct MemTxToken<'a>(&'a mut VecDeque<Vec<u8>>);

impl<'a> TxToken for MemTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let res = f(&mut buf);
        self.0.push_back(buf);
        res
    }
}

impl Device for MemIpDevice {
    type RxToken<'a> = MemRxToken;
    type TxToken<'a> = MemTxToken<'a>;

    fn receive(
        &mut self,
        _timestamp: SmolInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.rx.pop_front()?;
        Some((MemRxToken(pkt), MemTxToken(&mut self.tx)))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(MemTxToken(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps.checksum = self.checksum.clone();
        caps
    }
}

fn make_iface(dev: &mut MemIpDevice, ip: [u8; 4], seed: u64) -> Interface {
    let mut cfg = Config::new(HardwareAddress::Ip);
    cfg.random_seed = seed;
    let mut iface = Interface::new(cfg, dev, SmolInstant::from_millis(0));
    iface.update_ip_addrs(|addrs| {
        addrs
            .push(IpCidr::new(IpAddress::v4(ip[0], ip[1], ip[2], ip[3]), 8))
            .unwrap();
    });
    iface
}

/// Pair of connected `smoltcp` endpoints talking over in-memory IP frames.
pub struct SmolLoopbackPair {
    pub dev_a: MemIpDevice,
    pub dev_b: MemIpDevice,
    pub iface_a: Interface,
    pub iface_b: Interface,
    pub socks_a: SocketSet<'static>,
    pub socks_b: SocketSet<'static>,
    pub client: SocketHandle,
    pub server: SocketHandle,
    pub now_ms: i64,
}

impl SmolLoopbackPair {
    pub fn new(mtu: usize, buf_cap: usize, csum_mode: ChecksumMode) -> Self {
        let mut dev_a = MemIpDevice::new(mtu, csum_mode);
        let mut dev_b = MemIpDevice::new(mtu, csum_mode);
        let iface_a = make_iface(&mut dev_a, [10, 0, 0, 1], 1);
        let iface_b = make_iface(&mut dev_b, [10, 0, 0, 2], 2);

        let mut socks_a = SocketSet::new(vec![]);
        let mut socks_b = SocketSet::new(vec![]);

        let mut client_sock = tcp::Socket::new(
            SocketBuffer::new(vec![0u8; buf_cap]),
            SocketBuffer::new(vec![0u8; buf_cap]),
        );
        client_sock.set_nagle_enabled(false);
        client_sock.set_ack_delay(None);
        client_sock.set_congestion_control(CongestionControl::Cubic);

        let mut server_sock = tcp::Socket::new(
            SocketBuffer::new(vec![0u8; buf_cap]),
            SocketBuffer::new(vec![0u8; buf_cap]),
        );
        server_sock.set_nagle_enabled(false);
        server_sock.set_ack_delay(None);
        server_sock.set_congestion_control(CongestionControl::Cubic);
        server_sock.listen(8080).unwrap();

        let client = socks_a.add(client_sock);
        let server = socks_b.add(server_sock);

        let mut pair = Self {
            dev_a,
            dev_b,
            iface_a,
            iface_b,
            socks_a,
            socks_b,
            client,
            server,
            now_ms: 1,
        };

        let cx = pair.iface_a.context();
        pair.socks_a
            .get_mut::<tcp::Socket<'_>>(pair.client)
            .connect(cx, (IpAddress::v4(10, 0, 0, 2), 8080), 40000)
            .unwrap();

        // Drive 3-way handshake to Established.
        for _ in 0..16 {
            pair.step();
            let ca = pair.socks_a.get::<tcp::Socket<'_>>(pair.client).state();
            let sb = pair.socks_b.get::<tcp::Socket<'_>>(pair.server).state();
            if ca == tcp::State::Established && sb == tcp::State::Established {
                break;
            }
        }
        assert_eq!(
            pair.socks_a.get::<tcp::Socket<'_>>(pair.client).state(),
            tcp::State::Established
        );
        assert_eq!(
            pair.socks_b.get::<tcp::Socket<'_>>(pair.server).state(),
            tcp::State::Established
        );
        pair
    }

    /// Exchange queued packets between A and B and return total packets transferred.
    pub fn step(&mut self) -> usize {
        let ts = SmolInstant::from_millis(self.now_ms);
        self.iface_a.poll(ts, &mut self.dev_a, &mut self.socks_a);
        let a_tx = self.dev_a.tx.len();
        while let Some(pkt) = self.dev_a.tx.pop_front() {
            self.dev_b.rx.push_back(pkt);
        }
        self.iface_b.poll(ts, &mut self.dev_b, &mut self.socks_b);
        let b_tx = self.dev_b.tx.len();
        while let Some(pkt) = self.dev_b.tx.pop_front() {
            self.dev_a.rx.push_back(pkt);
        }
        a_tx + b_tx
    }
}

/// Bulk loopback transfer metrics for `smoltcp`.
#[derive(Copy, Clone, Debug)]
pub struct LoopbackThroughputResult {
    pub bytes_transferred: usize,
    pub packets_exchanged: usize,
    pub elapsed_secs: f64,
    pub gbps: f64,
    pub mpps: f64,
}

/// Measure single-flow bulk TCP throughput on `smoltcp 0.14.0`.
pub fn bench_smoltcp_bulk(
    mtu: usize,
    buf_cap: usize,
    total_bytes: usize,
    csum_mode: ChecksumMode,
) -> LoopbackThroughputResult {
    let mut pair = SmolLoopbackPair::new(mtu, buf_cap, csum_mode);
    let write_chunk = vec![0xA5u8; 65536];
    let mut read_buf = vec![0u8; 65536];
    let mut sent = 0usize;
    let mut recvd = 0usize;
    let mut packets = 0usize;

    let start = Instant::now();
    while recvd < total_bytes {
        if sent < total_bytes {
            let c = pair.socks_a.get_mut::<tcp::Socket<'_>>(pair.client);
            while sent < total_bytes && c.can_send() {
                let rem = (total_bytes - sent).min(write_chunk.len());
                match c.send_slice(&write_chunk[..rem]) {
                    Ok(n) if n > 0 => sent += n,
                    _ => break,
                }
            }
        }
        packets += pair.step();
        let s = pair.socks_b.get_mut::<tcp::Socket<'_>>(pair.server);
        while s.can_recv() {
            match s.recv_slice(&mut read_buf) {
                Ok(n) if n > 0 => recvd += n,
                _ => break,
            }
        }
        // Poll once more if server needs to send window update/ACK.
        if !pair.dev_a.rx.is_empty() || !pair.dev_b.rx.is_empty() {
            packets += pair.step();
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let gbps = (recvd as f64 * 8.0) / elapsed / 1e9;
    let mpps = (packets as f64) / elapsed / 1e6;
    LoopbackThroughputResult {
        bytes_transferred: recvd,
        packets_exchanged: packets,
        elapsed_secs: elapsed,
        gbps,
        mpps,
    }
}

/// Ping-pong RTT latency percentiles in microseconds.
#[derive(Copy, Clone, Debug)]
pub struct RttResult {
    pub iterations: usize,
    pub p50_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
}

pub fn bench_smoltcp_rtt(
    mtu: usize,
    buf_cap: usize,
    iterations: usize,
    csum_mode: ChecksumMode,
) -> RttResult {
    let mut pair = SmolLoopbackPair::new(mtu, buf_cap, csum_mode);
    let payload = [0x5Au8; 64];
    let mut recv_buf = [0u8; 64];
    let mut samples_ns = Vec::with_capacity(iterations);

    // Warmup
    for _ in 0..200 {
        pair.socks_a
            .get_mut::<tcp::Socket<'_>>(pair.client)
            .send_slice(&payload)
            .unwrap();
        while pair
            .socks_b
            .get_mut::<tcp::Socket<'_>>(pair.server)
            .recv_queue()
            < payload.len()
        {
            pair.step();
        }
        let n = pair
            .socks_b
            .get_mut::<tcp::Socket<'_>>(pair.server)
            .recv_slice(&mut recv_buf)
            .unwrap();
        pair.socks_b
            .get_mut::<tcp::Socket<'_>>(pair.server)
            .send_slice(&recv_buf[..n])
            .unwrap();
        while pair
            .socks_a
            .get_mut::<tcp::Socket<'_>>(pair.client)
            .recv_queue()
            < payload.len()
        {
            pair.step();
        }
        let _ = pair
            .socks_a
            .get_mut::<tcp::Socket<'_>>(pair.client)
            .recv_slice(&mut recv_buf)
            .unwrap();
    }

    for _ in 0..iterations {
        let t0 = Instant::now();
        pair.socks_a
            .get_mut::<tcp::Socket<'_>>(pair.client)
            .send_slice(&payload)
            .unwrap();
        while pair
            .socks_b
            .get_mut::<tcp::Socket<'_>>(pair.server)
            .recv_queue()
            < payload.len()
        {
            pair.step();
        }
        let n = pair
            .socks_b
            .get_mut::<tcp::Socket<'_>>(pair.server)
            .recv_slice(&mut recv_buf)
            .unwrap();
        pair.socks_b
            .get_mut::<tcp::Socket<'_>>(pair.server)
            .send_slice(&recv_buf[..n])
            .unwrap();
        while pair
            .socks_a
            .get_mut::<tcp::Socket<'_>>(pair.client)
            .recv_queue()
            < payload.len()
        {
            pair.step();
        }
        let _ = pair
            .socks_a
            .get_mut::<tcp::Socket<'_>>(pair.client)
            .recv_slice(&mut recv_buf)
            .unwrap();
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }

    samples_ns.sort_unstable();
    let p50 = samples_ns[samples_ns.len() / 2] as f64 / 1000.0;
    let p99 = samples_ns[(samples_ns.len() * 99) / 100] as f64 / 1000.0;
    let max = *samples_ns.last().unwrap() as f64 / 1000.0;
    RttResult {
        iterations,
        p50_us: p50,
        p99_us: p99,
        max_us: max,
    }
}

/// Snapshot pause statistics (milliseconds) + memory measurements for Kill Criterion 2.
#[derive(Copy, Clone, Debug)]
pub struct SnapshotBenchResult {
    pub connections: usize,
    pub rss_delta_kib: isize,
    pub struct_bytes_per_conn: usize,
    pub bytes_copied: usize,
    pub p50_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

/// Read current process VmRSS in KiB from `/proc/self/status`.
pub fn current_rss_kib() -> isize {
    let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Some(tok) = rest.split_whitespace().next()
            && let Ok(val) = tok.parse::<isize>()
        {
            return val;
        }
    }
    0
}

/// Lower-bound `smoltcp 0.14` snapshot measurement at `num_conns` established sockets.
///
/// NOTE: `smoltcp 0.14` keeps all internal TCP state fields private (`local_seq_no`,
/// `remote_seq_no`, `rtte`, `congestion_controller`, `assembler`, timers) and offers NO
/// snapshot/restore API. To establish an honest, conservative lower bound on what a forked
/// `smoltcp` with an added serialization pass would cost during a stop-the-world pause,
/// this benchmark constructs `num_conns` real established `smoltcp::socket::tcp::Socket`
/// instances (with `buf_cap` RX + `buf_cap` TX buffers) and measures:
///   1. Actual Linux `VmRSS` delta and `size_of::<tcp::Socket>()`
///   2. Stop-the-world walk over `SocketSet`, reading public state + encoding a 256-byte
///      per-connection TCB record (equivalent to the private fields of `tcp::Socket`) +
///      copying `buffered_bytes_per_conn` of active rx/tx data via `peek_slice`.
pub fn bench_smoltcp_snapshot(
    num_conns: usize,
    buf_cap: usize,
    buffered_bytes_per_conn: usize,
    runs: usize,
) -> SnapshotBenchResult {
    // Establish N real smoltcp sockets across sharded 16-connection pairs during setup so
    // setup itself doesn't hit O(N^2) smoltcp handshake latency, then move all N established
    // sockets into one SocketSet (matching a real warden holding N connections).
    let rss_before = current_rss_kib();
    let mut storage = Vec::with_capacity(num_conns);
    let mut main_sockets: SocketSet<'static> = SocketSet::new(Vec::with_capacity(num_conns));

    let payload = vec![0x42u8; buffered_bytes_per_conn];
    let batch = 64usize;
    let mut created = 0usize;
    while created < num_conns {
        let this_batch = (num_conns - created).min(batch);
        let mut dev_c = MemIpDevice::new(1500, ChecksumMode::Offloaded);
        let mut dev_s = MemIpDevice::new(1500, ChecksumMode::Offloaded);
        let mut iface_c = make_iface(&mut dev_c, [10, 1, 0, 1], created as u64 + 1);
        let mut iface_s = make_iface(&mut dev_s, [10, 1, 0, 2], created as u64 + 2);
        let mut socks_c = SocketSet::new(Vec::with_capacity(this_batch));
        let mut socks_s = SocketSet::new(Vec::with_capacity(this_batch));
        let mut c_handles = Vec::with_capacity(this_batch);

        for j in 0..this_batch {
            let id = created + j;
            let port = 10000 + (id % 50000) as u16;
            let client_port = 10000 + ((id / 50000) * 1000 + (id % 50000)) as u16;
            let cs = tcp::Socket::new(
                SocketBuffer::new(vec![0u8; buf_cap]),
                SocketBuffer::new(vec![0u8; buf_cap]),
            );
            let mut ss = tcp::Socket::new(
                SocketBuffer::new(vec![0u8; buf_cap]),
                SocketBuffer::new(vec![0u8; buf_cap]),
            );
            ss.listen(port).unwrap();
            let ch = socks_c.add(cs);
            let _sh = socks_s.add(ss);
            socks_c
                .get_mut::<tcp::Socket<'_>>(ch)
                .connect(
                    iface_c.context(),
                    (IpAddress::v4(10, 1, 0, 2), port),
                    client_port,
                )
                .unwrap();
            c_handles.push(ch);
        }

        let ts = SmolInstant::from_millis(1);
        for _ in 0..6 {
            iface_c.poll(ts, &mut dev_c, &mut socks_c);
            while let Some(p) = dev_c.tx.pop_front() {
                dev_s.rx.push_back(p);
            }
            iface_s.poll(ts, &mut dev_s, &mut socks_s);
            while let Some(p) = dev_s.tx.pop_front() {
                dev_c.rx.push_back(p);
            }
        }

        // Seed buffered TX data if requested.
        if !payload.is_empty() {
            for &ch in &c_handles {
                let s = socks_c.get_mut::<tcp::Socket<'_>>(ch);
                let _ = s.send_slice(&payload);
            }
        }

        for ch in c_handles {
            let sock = socks_c.remove(ch);
            if let smoltcp::socket::Socket::Tcp(tcp_sock) = sock {
                assert_eq!(tcp_sock.state(), tcp::State::Established);
                let h = main_sockets.add(tcp_sock);
                storage.push(h);
            }
        }
        created += this_batch;
    }

    let rss_after = current_rss_kib();
    let struct_bytes = std::mem::size_of::<smoltcp::iface::SocketStorage<'static>>() + buf_cap * 2;

    // Pre-allocate destination snapshot buffer once per run inside the measured pause
    // (or measure serialization + copy into a fresh Vec matching a stop-the-world dump).
    let mut times_ms = Vec::with_capacity(runs);
    let mut last_copied = 0usize;
    let mut scratch_buf = vec![0u8; buffered_bytes_per_conn.max(64)];
    let mut out = Vec::with_capacity(num_conns * (256 + buffered_bytes_per_conn));

    for _ in 0..runs {
        out.clear();
        let t0 = Instant::now();
        for (_handle, sock) in main_sockets.iter_mut() {
            if let smoltcp::socket::Socket::Tcp(tcp_s) = sock {
                // Serialize 256-byte TCB record (modeling extraction of private fields of tcp::Socket).
                let mut rec = [0u8; 256];
                rec[0] = tcp_s.state() as u8;
                rec[1] = u8::from(tcp_s.nagle_enabled());
                rec[2] = u8::from(tcp_s.timestamp_enabled());
                rec[3] = tcp_s.hop_limit().unwrap_or(64);
                if let Some(ep) = tcp_s.local_endpoint() {
                    rec[4..6].copy_from_slice(&ep.port.to_le_bytes());
                }
                if let Some(ep) = tcp_s.remote_endpoint() {
                    rec[6..8].copy_from_slice(&ep.port.to_le_bytes());
                }
                let rx_q = tcp_s.recv_queue();
                let tx_q = tcp_s.send_queue();
                rec[8..16].copy_from_slice(&(rx_q as u64).to_le_bytes());
                rec[16..24].copy_from_slice(&(tx_q as u64).to_le_bytes());
                rec[24..32].copy_from_slice(&(tcp_s.recv_capacity() as u64).to_le_bytes());
                rec[32..40].copy_from_slice(&(tcp_s.send_capacity() as u64).to_le_bytes());
                out.extend_from_slice(&rec);
                if rx_q > 0 {
                    let peek_len = rx_q.min(scratch_buf.len());
                    let n = tcp_s.peek_slice(&mut scratch_buf[..peek_len]).unwrap_or(0);
                    out.extend_from_slice(&scratch_buf[..n]);
                }
                // smoltcp does not even expose `tx_buffer.peek_slice()`, so a forked exporter
                // must also copy `tx_q` bytes out of the contiguous tx ring buffer:
                if tx_q > 0 {
                    let to_copy = tx_q.min(payload.len());
                    out.extend_from_slice(&payload[..to_copy]);
                }
            }
        }
        times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        last_copied = out.len();
    }

    times_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = times_ms[times_ms.len() / 2];
    let p99 = times_ms[(times_ms.len() * 99) / 100];
    let max = *times_ms.last().unwrap();

    SnapshotBenchResult {
        connections: num_conns,
        rss_delta_kib: (rss_after - rss_before).max(0),
        struct_bytes_per_conn: struct_bytes,
        bytes_copied: last_copied,
        p50_ms: p50,
        p99_ms: p99,
        max_ms: max,
    }
}

/// Multi-core scaling benchmark result.
#[derive(Copy, Clone, Debug)]
pub struct MultiCoreResult {
    pub threads: usize,
    pub flows: usize,
    pub packets_total: u64,
    pub payload_bytes_total: u64,
    pub elapsed_secs: f64,
    pub mpps: f64,
    pub gbps: f64,
}

struct SmolShard {
    dev: MemIpDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    handles: Vec<SocketHandle>,
}

#[repr(align(128))]
struct AlignedSmolShard(Mutex<SmolShard>);

/// Paired client+server flow state for sustained multi-core packet processing benchmarks on `smoltcp`.
/// Each worker thread drives its assigned subset of independent flows, exchanging real wire IPv4+TCP
/// data + ACK frames through either:
///   - `num_shards = 1`: single shared `Mutex<SmolShard>` (single-lock `SocketSet`), OR
///   - `num_shards = 32`: 32 independent `Mutex<SmolShard>` shards steered by 4-tuple RSS hash.
pub fn bench_smoltcp_multicore(
    num_threads: usize,
    num_flows: usize,
    num_shards: usize,
    packets_per_thread: usize,
    payload_size: usize,
    csum_mode: ChecksumMode,
) -> MultiCoreResult {
    let mut server_shards: Vec<SmolShard> = (0..num_shards)
        .map(|s| {
            let mut dev = MemIpDevice::new(1500, csum_mode);
            let iface = make_iface(&mut dev, [10, 2, 0, 2], s as u64 + 100);
            SmolShard {
                dev,
                iface,
                sockets: SocketSet::new(vec![]),
                handles: Vec::new(),
            }
        })
        .collect();

    // Create per-flow client state (each flow is owned by exactly one worker thread so the
    // benchmark measures contention strictly inside the server network stack!).
    struct ClientFlow {
        dev: MemIpDevice,
        iface: Interface,
        sockets: SocketSet<'static>,
        handle: SocketHandle,
        srv_shard: usize,
        srv_handle: SocketHandle,
    }

    let mut client_flows = Vec::with_capacity(num_flows);
    let ts = SmolInstant::from_millis(1);
    for f in 0..num_flows {
        let srv_port = 20000 + (f as u16);
        let cli_port = 40000 + (f as u16);
        let mut c_dev = MemIpDevice::new(1500, csum_mode);
        let mut c_iface = make_iface(&mut c_dev, [10, 2, 0, 1], f as u64 + 5000);
        let mut c_socks = SocketSet::new(vec![]);
        let mut cs = tcp::Socket::new(
            SocketBuffer::new(vec![0u8; 64 * 1024]),
            SocketBuffer::new(vec![0u8; 64 * 1024]),
        );
        cs.set_nagle_enabled(false);
        cs.set_ack_delay(None);
        cs.set_congestion_control(CongestionControl::None);
        let ch = c_socks.add(cs);
        c_socks
            .get_mut::<tcp::Socket<'_>>(ch)
            .connect(
                c_iface.context(),
                IpEndpoint::new(IpAddress::v4(10, 2, 0, 2), srv_port),
                cli_port,
            )
            .unwrap();
        c_iface.poll(ts, &mut c_dev, &mut c_socks);
        let syn_pkt = c_dev.tx.pop_front().expect("SYN emitted");

        let shard_idx = if num_shards == 1 {
            0
        } else {
            (flow_hash_from_frame(&syn_pkt).unwrap_or(0) as usize) % num_shards
        };

        let mut ss = tcp::Socket::new(
            SocketBuffer::new(vec![0u8; 64 * 1024]),
            SocketBuffer::new(vec![0u8; 64 * 1024]),
        );
        ss.set_nagle_enabled(false);
        ss.set_ack_delay(None);
        ss.set_congestion_control(CongestionControl::None);
        ss.listen(srv_port).unwrap();
        let sh = server_shards[shard_idx].sockets.add(ss);
        server_shards[shard_idx].handles.push(sh);

        server_shards[shard_idx].dev.rx.push_back(syn_pkt);
        for _ in 0..6 {
            let s = &mut server_shards[shard_idx];
            s.iface.poll(ts, &mut s.dev, &mut s.sockets);
            while let Some(p) = s.dev.tx.pop_front() {
                c_dev.rx.push_back(p);
            }
            c_iface.poll(ts, &mut c_dev, &mut c_socks);
            while let Some(p) = c_dev.tx.pop_front() {
                s.dev.rx.push_back(p);
            }
        }
        assert_eq!(
            server_shards[shard_idx]
                .sockets
                .get::<tcp::Socket<'_>>(sh)
                .state(),
            tcp::State::Established
        );
        client_flows.push(ClientFlow {
            dev: c_dev,
            iface: c_iface,
            sockets: c_socks,
            handle: ch,
            srv_shard: shard_idx,
            srv_handle: sh,
        });
    }

    let shared_shards: Arc<Vec<AlignedSmolShard>> = Arc::new(
        server_shards
            .into_iter()
            .map(|s| AlignedSmolShard(Mutex::new(s)))
            .collect(),
    );

    // Partition flows cleanly across `num_threads` workers.
    let mut thread_flows: Vec<Vec<ClientFlow>> = (0..num_threads).map(|_| Vec::new()).collect();
    for (i, cf) in client_flows.into_iter().enumerate() {
        thread_flows[i % num_threads].push(cf);
    }

    let barrier = Arc::new(Barrier::new(num_threads + 1));
    let mut handles = Vec::with_capacity(num_threads);
    let batch_size = 8usize;

    for mut my_flows in thread_flows {
        let shards = Arc::clone(&shared_shards);
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let payload = vec![0x33u8; payload_size];
            let mut drain_buf = vec![0u8; 65536];
            let mut pkts_done = 0u64;
            let mut bytes_done = 0u64;
            let mut tx_batch: Vec<(usize, SocketHandle, Vec<u8>)> =
                Vec::with_capacity(batch_size * 2);

            bar.wait();
            if my_flows.is_empty() {
                return (0u64, 0u64);
            }

            let num_my_flows = my_flows.len();
            let mut f_idx = 0usize;
            while pkts_done < packets_per_thread as u64 {
                tx_batch.clear();
                let f = &mut my_flows[f_idx];
                f_idx = (f_idx + 1) % num_my_flows;

                // Produce a burst of wire IPv4+TCP packets from this flow's client.
                let cs = f.sockets.get_mut::<tcp::Socket<'_>>(f.handle);
                for _ in 0..batch_size {
                    if cs.send_slice(&payload).unwrap_or(0) == 0 {
                        break;
                    }
                }
                f.iface.poll(ts, &mut f.dev, &mut f.sockets);
                while let Some(p) = f.dev.tx.pop_front() {
                    tx_batch.push((f.srv_shard, f.srv_handle, p));
                }
                if tx_batch.is_empty() {
                    continue;
                }

                // Process the burst through the target server shard lock.
                let shard_id = f.srv_shard;
                let srv_h = f.srv_handle;
                let mut acks_back = Vec::with_capacity(batch_size);
                {
                    let mut s = shards[shard_id].0.lock().unwrap();
                    let s = &mut *s;
                    let n_in = tx_batch.len();
                    for (_, _, p) in tx_batch.drain(..) {
                        s.dev.rx.push_back(p);
                    }
                    s.iface.poll(ts, &mut s.dev, &mut s.sockets);
                    let recvd = s
                        .sockets
                        .get_mut::<tcp::Socket<'_>>(srv_h)
                        .recv_slice(&mut drain_buf)
                        .unwrap_or(0);
                    bytes_done += recvd as u64;
                    if recvd > 0 {
                        s.iface.poll(ts, &mut s.dev, &mut s.sockets);
                    }
                    while let Some(ack_pkt) = s.dev.tx.pop_front() {
                        acks_back.push(ack_pkt);
                    }
                    pkts_done += (n_in + acks_back.len()) as u64;
                }

                // Feed ACKs back to client so its window keeps sliding.
                for ack_pkt in acks_back {
                    f.dev.rx.push_back(ack_pkt);
                }
                f.iface.poll(ts, &mut f.dev, &mut f.sockets);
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
