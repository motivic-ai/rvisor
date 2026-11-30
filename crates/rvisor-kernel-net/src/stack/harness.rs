//! Deterministic packet-level test harness (`TestNet` and `TwoNodeLink`) modeled
//! after gVisor's `pkg/tcpip/transport/tcp/testing/context/context.go`.

use std::collections::VecDeque;
use std::net::Ipv4Addr;

use crate::abi::{AF_INET, AF_INET6, DeferredActions, SOL_SOCKET};
use crate::addr::{SandboxId, SandboxNetworkIdentity};
use crate::stack::NetStack;
use crate::tcp::{LossEvent, RecoveryStats, SocketAddr, TcpConfig, TcpSocketId};
use crate::wire::icmp::build_icmp_ptb_vec;
use crate::wire::ip::IpAddrBytes;
use crate::wire::nic::{CapturedFrame, ChecksumMode, NicFrameMeta, VecTxSink};
use crate::wire::tcp::{
    ParsedTcpSegment, TCP_ACK, TCP_SYN, TcpOptions, TcpTxParams, build_ip_tcp_vec, parse_ip_tcp,
};

const SO_SNDBUF: i32 = 7;

/// Default peer IPv4/IPv6 addresses for deterministic packet-level tests.
pub const TEST_PEER_IPV4: IpAddrBytes = IpAddrBytes::v4(198, 51, 100, 200);
pub const TEST_PEER_IPV6: IpAddrBytes = IpAddrBytes::v6([
    0xfd, 0x00, 0x72, 0x76, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x99,
]);

/// Bookkeeping for a simulated remote TCP peer in packet-level conformance tests.
#[derive(Copy, Clone, Debug)]
pub struct PeerConnState {
    pub local_ip: IpAddrBytes,
    pub local_port: u16,
    pub peer_ip: IpAddrBytes,
    pub peer_port: u16,
    pub peer_seq: u32,
    pub peer_ack: u32,
    pub peer_wnd: u16,
    pub peer_wscale: Option<u8>,
    pub local_wscale: Option<u8>,
    pub ts_enabled: bool,
    pub last_local_tsval: u32,
    pub peer_tsval: u32,
    pub sack_permitted: bool,
}

/// Deterministic single-node packet-level test harness with fake monotonic clock.
pub struct TestNet {
    pub stack: NetStack,
    pub now_us: u64,
    pub tx_frames: VecDeque<CapturedFrame>,
    pub wakes: DeferredActions,
}

impl TestNet {
    pub fn new_default() -> Self {
        Self::with_config(TcpConfig::default())
    }

    pub fn with_config(config: TcpConfig) -> Self {
        let id = SandboxId::new(1, 1);
        let identity = SandboxNetworkIdentity::new_default(id);
        let stack = NetStack::new(identity, 4, config);
        Self {
            stack,
            now_us: 1_000_000, // Start at t = 1.0s so timer deadlines > 0 cleanly.
            tx_frames: VecDeque::new(),
            wakes: DeferredActions::new(),
        }
    }

    pub fn local_v4(&self) -> IpAddrBytes {
        IpAddrBytes::from_v4(self.stack.identity().local_ipv4)
    }

    pub fn local_v6(&self) -> IpAddrBytes {
        IpAddrBytes::from_v6(self.stack.identity().ipv6_addr)
    }

    pub fn drain_stack_tx(&mut self) {
        let mut sink = VecTxSink::new();
        let (_, acts) = self.stack.drain_tx_batch(&mut sink, self.now_us);
        self.wakes.extend(acts);
        self.tx_frames.extend(sink.frames);
    }

    pub fn advance_us(&mut self, delta_us: u64) {
        self.now_us = self.now_us.saturating_add(delta_us);
        let acts = self.stack.poll_timers(self.now_us);
        self.wakes.extend(acts);
        self.drain_stack_tx();
    }

    pub fn advance_ms(&mut self, delta_ms: u64) {
        self.advance_us(delta_ms.saturating_mul(1_000));
    }

    pub fn inject_raw(&mut self, frame: &[u8]) {
        let meta = NicFrameMeta::new(0, 0, frame.len() as u32);
        self.inject_with_meta(meta, frame);
    }

    pub fn inject_with_meta(&mut self, meta: NicFrameMeta, frame: &[u8]) {
        let (_, acts) = self.stack.process_rx_batch(&[(meta, frame)], self.now_us);
        self.wakes.extend(acts);
        self.drain_stack_tx();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn inject_tcp(
        &mut self,
        src_ip: &IpAddrBytes,
        dst_ip: &IpAddrBytes,
        src_port: u16,
        dst_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        options: &TcpOptions,
        payload: &[u8],
    ) {
        let params = TcpTxParams {
            src_ip,
            dst_ip,
            src_port,
            dst_port,
            seq,
            ack,
            flags,
            window,
            ipv4_id: 1,
            ttl: 64,
            dscp_ecn: 0,
            options,
            csum: self.stack.config().checksum,
        };
        let pkt = build_ip_tcp_vec(&params, payload);
        self.inject_raw(&pkt);
    }

    pub fn pop_tx(&mut self) -> Option<CapturedFrame> {
        self.drain_stack_tx();
        self.tx_frames.pop_front()
    }

    pub fn pop_tx_tcp(&mut self) -> Option<(Vec<u8>, TcpHeaderSnapshot)> {
        while let Some(f) = self.pop_tx() {
            if let Some(p) = parse_ip_tcp(&f.bytes, self.stack.config().checksum) {
                let snap = TcpHeaderSnapshot::from_parsed(&p);
                return Some((f.bytes, snap));
            }
        }
        None
    }

    pub fn drain_all_tx(&mut self) -> Vec<CapturedFrame> {
        self.drain_stack_tx();
        self.tx_frames.drain(..).collect()
    }

    /// Perform a full packet-level active 3-way handshake (`SYN -> SYN|ACK -> ACK`) and return
    /// `(TcpSocketId, PeerConnState)`.
    pub fn create_active_established_v4(
        &mut self,
        peer_port: u16,
        peer_iss: u32,
        peer_opts: TcpOptions,
    ) -> (TcpSocketId, PeerConnState) {
        let sock = self.stack.tcp_socket(AF_INET).unwrap();
        let peer_ip = TEST_PEER_IPV4;
        let (_, acts) = self
            .stack
            .tcp_connect(sock, SocketAddr::new(peer_ip, peer_port), self.now_us)
            .unwrap();
        self.wakes.extend(acts);
        self.drain_stack_tx();

        let (_, syn) = self.pop_tx_tcp().expect("expected outgoing SYN");
        assert_eq!(syn.flags & (TCP_SYN | TCP_ACK), TCP_SYN);

        let mut sa_opts = peer_opts;
        if let Some((local_ts, _)) = syn.options.timestamp
            && let Some((peer_ts, _)) = sa_opts.timestamp
        {
            sa_opts.timestamp = Some((peer_ts, local_ts));
        }

        self.advance_ms(10);
        self.inject_tcp(
            &peer_ip,
            &syn.src_ip,
            peer_port,
            syn.src_port,
            peer_iss,
            syn.seq.wrapping_add(1),
            TCP_SYN | TCP_ACK,
            32_768,
            &sa_opts,
            &[],
        );

        let (_, ack_pkt) = self.pop_tx_tcp().expect("expected handshake ACK");
        assert_eq!(ack_pkt.flags & (TCP_SYN | TCP_ACK), TCP_ACK);
        assert_eq!(ack_pkt.ack, peer_iss.wrapping_add(1));

        let peer = PeerConnState {
            local_ip: syn.src_ip,
            local_port: syn.src_port,
            peer_ip,
            peer_port,
            peer_seq: peer_iss.wrapping_add(1),
            peer_ack: syn.seq.wrapping_add(1),
            peer_wnd: 32_768,
            peer_wscale: peer_opts.window_scale,
            local_wscale: syn.options.window_scale,
            ts_enabled: syn.options.timestamp.is_some() && peer_opts.timestamp.is_some(),
            last_local_tsval: ack_pkt.options.timestamp.map(|(v, _)| v).unwrap_or(0),
            peer_tsval: peer_opts.timestamp.map(|(v, _)| v).unwrap_or(100),
            sack_permitted: syn.options.sack_permitted && peer_opts.sack_permitted,
        };
        (sock, peer)
    }

    /// Perform a full packet-level passive 3-way handshake on a listening IPv4 socket.
    pub fn create_passive_established_v4(
        &mut self,
        listen_port: u16,
        peer_port: u16,
        peer_iss: u32,
        peer_opts: TcpOptions,
    ) -> (TcpSocketId, TcpSocketId, PeerConnState) {
        let listener = self.stack.tcp_socket(AF_INET).unwrap();
        self.stack
            .tcp_bind(
                listener,
                SocketAddr::new(IpAddrBytes::UNSPEC_V4, listen_port),
            )
            .unwrap();
        self.stack.tcp_listen(listener, 16).unwrap();

        let local_ip = self.local_v4();
        let peer_ip = TEST_PEER_IPV4;
        self.inject_tcp(
            &peer_ip,
            &local_ip,
            peer_port,
            listen_port,
            peer_iss,
            0,
            TCP_SYN,
            32_768,
            &peer_opts,
            &[],
        );
        let (_, syn_ack) = self.pop_tx_tcp().expect("expected SYN-ACK");
        assert_eq!(syn_ack.flags & (TCP_SYN | TCP_ACK), TCP_SYN | TCP_ACK);
        assert_eq!(syn_ack.ack, peer_iss.wrapping_add(1));

        let mut ack_opts = TcpOptions::default();
        if let Some((local_ts, _)) = syn_ack.options.timestamp
            && let Some((peer_ts, _)) = peer_opts.timestamp
        {
            ack_opts.timestamp = Some((peer_ts + 10, local_ts));
        }

        self.advance_ms(10);
        self.inject_tcp(
            &peer_ip,
            &local_ip,
            peer_port,
            listen_port,
            peer_iss.wrapping_add(1),
            syn_ack.seq.wrapping_add(1),
            TCP_ACK,
            32_768,
            &ack_opts,
            &[],
        );

        let (child, _) = self
            .stack
            .tcp_accept(listener)
            .expect("expected accepted child");
        let peer = PeerConnState {
            local_ip,
            local_port: listen_port,
            peer_ip,
            peer_port,
            peer_seq: peer_iss.wrapping_add(1),
            peer_ack: syn_ack.seq.wrapping_add(1),
            peer_wnd: 32_768,
            peer_wscale: peer_opts.window_scale,
            local_wscale: syn_ack.options.window_scale,
            ts_enabled: syn_ack.options.timestamp.is_some() && peer_opts.timestamp.is_some(),
            last_local_tsval: syn_ack.options.timestamp.map(|(v, _)| v).unwrap_or(0),
            peer_tsval: peer_opts.timestamp.map(|(v, _)| v + 10).unwrap_or(110),
            sack_permitted: syn_ack.options.sack_permitted && peer_opts.sack_permitted,
        };
        (listener, child, peer)
    }

    pub fn create_active_established_v6(
        &mut self,
        peer_port: u16,
        peer_iss: u32,
        peer_opts: TcpOptions,
    ) -> (TcpSocketId, PeerConnState) {
        let sock = self.stack.tcp_socket(AF_INET6).unwrap();
        let peer_ip = TEST_PEER_IPV6;
        let (_, acts) = self
            .stack
            .tcp_connect(sock, SocketAddr::new(peer_ip, peer_port), self.now_us)
            .unwrap();
        self.wakes.extend(acts);
        self.drain_stack_tx();

        let (_, syn) = self.pop_tx_tcp().expect("expected outgoing IPv6 SYN");
        assert_eq!(syn.src_ip.version, 6);

        let mut sa_opts = peer_opts;
        if let Some((local_ts, _)) = syn.options.timestamp
            && let Some((peer_ts, _)) = sa_opts.timestamp
        {
            sa_opts.timestamp = Some((peer_ts, local_ts));
        }

        self.advance_ms(10);
        self.inject_tcp(
            &peer_ip,
            &syn.src_ip,
            peer_port,
            syn.src_port,
            peer_iss,
            syn.seq.wrapping_add(1),
            TCP_SYN | TCP_ACK,
            32_768,
            &sa_opts,
            &[],
        );

        let (_, ack_pkt) = self.pop_tx_tcp().expect("expected IPv6 handshake ACK");
        let peer = PeerConnState {
            local_ip: syn.src_ip,
            local_port: syn.src_port,
            peer_ip,
            peer_port,
            peer_seq: peer_iss.wrapping_add(1),
            peer_ack: syn.seq.wrapping_add(1),
            peer_wnd: 32_768,
            peer_wscale: peer_opts.window_scale,
            local_wscale: syn.options.window_scale,
            ts_enabled: syn.options.timestamp.is_some() && peer_opts.timestamp.is_some(),
            last_local_tsval: ack_pkt.options.timestamp.map(|(v, _)| v).unwrap_or(0),
            peer_tsval: peer_opts.timestamp.map(|(v, _)| v).unwrap_or(100),
            sack_permitted: syn.options.sack_permitted && peer_opts.sack_permitted,
        };
        (sock, peer)
    }
}

/// Owned snapshot of a parsed TCP packet's fields for assertions.
#[derive(Clone, Debug)]
pub struct TcpHeaderSnapshot {
    pub src_ip: IpAddrBytes,
    pub dst_ip: IpAddrBytes,
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub ttl: u8,
    pub ipv4_id: u16,
    pub dscp_ecn: u8,
    pub options: TcpOptions,
    pub payload: Vec<u8>,
}

impl TcpHeaderSnapshot {
    pub fn from_parsed(p: &ParsedTcpSegment<'_>) -> Self {
        Self {
            src_ip: p.src_ip,
            dst_ip: p.dst_ip,
            src_port: p.src_port,
            dst_port: p.dst_port,
            seq: p.seq,
            ack: p.ack,
            flags: p.flags,
            window: p.window,
            ttl: p.ttl,
            ipv4_id: p.ipv4_id,
            dscp_ecn: p.dscp_ecn,
            options: p.options,
            payload: p.payload.to_vec(),
        }
    }
}

/// Fault injection mode for [`TwoNodeLink`].
#[derive(Copy, Clone, Debug, Default)]
pub struct LinkFault {
    /// Drop any packet whose IP length exceeds `mtu_limit` (simulates black hole or emits ICMP PTB).
    pub mtu_limit: Option<usize>,
    /// When `true` and `mtu_limit` is exceeded, reply with ICMP Fragmentation Needed / Packet Too Big!
    pub send_icmp_ptb: bool,
    /// Reorder packets by holding every 2nd packet until the following packet passes.
    pub reorder_pairs: bool,
    /// Duplicate every data packet once.
    pub duplicate_data: bool,
    /// Drop every N-th frame (`Some(n)` drops frames where `seq_no % n == 0`).
    pub drop_every_nth: Option<usize>,
}

/// Deterministic two-node virtual network link connecting two [`NetStack`] instances
/// with programmable packet loss, reordering, duplication, and MTU black-hole faults.
pub struct TwoNodeLink {
    pub a: NetStack,
    pub b: NetStack,
    pub now_us: u64,
    pub fault: LinkFault,
    pub frames_transferred: usize,
    hold_buf: Option<CapturedFrame>,
}

impl TwoNodeLink {
    pub fn new(config: TcpConfig) -> Self {
        let id_a = SandboxNetworkIdentity::new(
            SandboxId::new(1, 1),
            crate::addr::DEFAULT_PRIVATE_PREFIX,
            crate::addr::DEFAULT_CONTROL_PREFIX,
            Ipv4Addr::new(10, 0, 0, 1),
            crate::abi::SandboxEpoch(1),
        );
        let id_b = SandboxNetworkIdentity::new(
            SandboxId::new(1, 2),
            crate::addr::DEFAULT_PRIVATE_PREFIX,
            crate::addr::DEFAULT_CONTROL_PREFIX,
            Ipv4Addr::new(10, 0, 0, 2),
            crate::abi::SandboxEpoch(1),
        );
        Self {
            a: NetStack::new(id_a, 4, config),
            b: NetStack::new(id_b, 4, config),
            now_us: 1_000_000,
            fault: LinkFault::default(),
            frames_transferred: 0,
            hold_buf: None,
        }
    }

    pub fn pump(&mut self, max_rounds: usize) -> usize {
        let mut total = 0usize;
        for _ in 0..max_rounds {
            let mut moved = 0usize;
            let mut a_tx = VecTxSink::new();
            let _ = self.a.drain_tx_batch(&mut a_tx, self.now_us);
            for f in a_tx.frames {
                moved += 1;
                self.deliver_frame(true, f);
            }
            let mut b_tx = VecTxSink::new();
            let _ = self.b.drain_tx_batch(&mut b_tx, self.now_us);
            for f in b_tx.frames {
                moved += 1;
                self.deliver_frame(false, f);
            }
            total += moved;
            if moved == 0 {
                break;
            }
        }
        total
    }

    pub fn advance_ms(&mut self, delta_ms: u64) {
        self.now_us += delta_ms * 1_000;
        let _ = self.a.poll_timers(self.now_us);
        let _ = self.b.poll_timers(self.now_us);
        self.pump(32);
    }

    fn deliver_frame(&mut self, a_to_b: bool, frame: CapturedFrame) {
        self.frames_transferred += 1;
        if let Some(nth) = self.fault.drop_every_nth
            && nth > 0
            && self.frames_transferred.is_multiple_of(nth)
        {
            return;
        }
        if let Some(mtu) = self.fault.mtu_limit
            && frame.bytes.len() > mtu
        {
            if self.fault.send_icmp_ptb && frame.bytes.len() >= 20 {
                let (router, src) = if (frame.bytes[0] >> 4) == 4 {
                    (
                        IpAddrBytes::v4(10, 0, 0, 254),
                        IpAddrBytes::v4(
                            frame.bytes[12],
                            frame.bytes[13],
                            frame.bytes[14],
                            frame.bytes[15],
                        ),
                    )
                } else {
                    let mut s = [0u8; 16];
                    s.copy_from_slice(&frame.bytes[8..24]);
                    (
                        IpAddrBytes::v6([0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xfe]),
                        IpAddrBytes::v6(s),
                    )
                };
                let ptb = build_icmp_ptb_vec(
                    &router,
                    &src,
                    mtu as u32,
                    &frame.bytes,
                    ChecksumMode::Software,
                );
                let pm = NicFrameMeta::new(0, 0, ptb.len() as u32);
                if a_to_b {
                    let _ = self.a.process_rx_batch(&[(pm, &ptb)], self.now_us);
                } else {
                    let _ = self.b.process_rx_batch(&[(pm, &ptb)], self.now_us);
                }
            }
            return;
        }

        let target = if a_to_b { &self.b } else { &self.a };
        if self.fault.reorder_pairs && a_to_b {
            if let Some(held) = self.hold_buf.take() {
                let _ = target.process_rx_batch(&[(frame.meta, &frame.bytes)], self.now_us);
                let _ = target.process_rx_batch(&[(held.meta, &held.bytes)], self.now_us);
                return;
            } else {
                self.hold_buf = Some(frame);
                return;
            }
        }

        let _ = target.process_rx_batch(&[(frame.meta, &frame.bytes)], self.now_us);
        if self.fault.duplicate_data && frame.bytes.len() > 60 {
            let _ = target.process_rx_batch(&[(frame.meta, &frame.bytes)], self.now_us);
        }
    }

    /// Bulk `total` bytes from a new connection of `a` to a listener on `b`, in virtual time,
    /// `a -> b` over `ab` and back over `ba`. `sndbuf` is the sender's `SO_SNDBUF` request
    /// (the kernel doubles it, as Linux does). Gives up after `VIRTUAL_TIMEOUT_US`.
    pub fn bulk_over_path(
        &self,
        ab: PathSpec,
        ba: PathSpec,
        sndbuf: Option<u32>,
        total: usize,
    ) -> BulkRun {
        const VIRTUAL_TIMEOUT_US: u64 = 300_000_000;
        let (a, b) = (&self.a, &self.b);
        let (mut ab, mut ba) = (EmulatedPath::new(ab), EmulatedPath::new(ba));
        let mut now = self.now_us;
        a.tcp_engine().set_loss_trace(true);

        let srv = b.tcp_socket(AF_INET).unwrap();
        b.tcp_bind(srv, SocketAddr::v4(0, 0, 0, 0, 7000)).unwrap();
        b.tcp_listen(srv, 8).unwrap();
        let cli = a.tcp_socket(AF_INET).unwrap();
        if let Some(size) = sndbuf {
            a.tcp_setsockopt(cli, SOL_SOCKET, SO_SNDBUF, &size.to_ne_bytes(), now)
                .unwrap();
        }
        let dst = SocketAddr::new(IpAddrBytes::from_v4(b.identity().local_ipv4), 7000);
        a.tcp_connect(cli, dst, now).unwrap();

        let chunk = vec![0x5Au8; 256 * 1024];
        let mut rbuf = vec![0u8; 1 << 20];
        let (mut sent, mut received) = (0usize, 0usize);
        let mut accepted = None;
        let (mut max_adv_wnd, mut wscale) = (0u32, 0u8);
        let mut start = None;
        let checksum = self.a.config().checksum;
        loop {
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
            ab.send(drain_frames(a, now), now);
            let back = drain_frames(b, now);
            for f in &back {
                if let Some(seg) = parse_ip_tcp(&f.bytes, checksum) {
                    if let Some(ws) = seg.options.window_scale {
                        wscale = ws;
                    }
                    if seg.flags & TCP_SYN == 0 {
                        max_adv_wnd = max_adv_wnd.max((seg.window as u32) << wscale);
                    }
                }
            }
            ba.send(back, now);
            if received >= total || now - self.now_us > VIRTUAL_TIMEOUT_US {
                break;
            }
            let next = [
                ab.next_arrival_us(),
                ba.next_arrival_us(),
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
        let info = a.tcp_engine().tcp_info(cli, now);
        BulkRun {
            received,
            elapsed_us: now - start.unwrap_or(now),
            dropped: ab.dropped,
            max_adv_wnd,
            retransmits: info.map_or(0, |i| i.tcpi_total_retrans),
            recovery: a.tcp_engine().recovery_stats(),
            events: a.tcp_engine().take_loss_trace(),
        }
    }
}

fn drain_frames(stack: &NetStack, now_us: u64) -> Vec<CapturedFrame> {
    let mut sink = VecTxSink::new();
    stack.drain_tx_batch(&mut sink, now_us);
    sink.frames
}

/// One direction of an emulated path in virtual time: frames wait in a drop-tail queue of
/// `queue_bytes` (0: unbounded) for a FIFO bottleneck of `rate_mbps`, then take `delay_us`.
#[derive(Copy, Clone, Debug)]
pub struct PathSpec {
    pub delay_us: u64,
    pub rate_mbps: u64,
    pub queue_bytes: u64,
    /// Every frame sent in `[from, to)` (virtual microseconds) is lost.
    pub outage_us: Option<(u64, u64)>,
}

/// Frames in flight on one [`PathSpec`], in arrival order.
pub struct EmulatedPath {
    pub spec: PathSpec,
    /// Frames the full queue dropped.
    pub dropped: usize,
    in_flight: VecDeque<(u64, CapturedFrame)>,
    busy_until_ns: u64,
}

impl EmulatedPath {
    pub fn new(spec: PathSpec) -> Self {
        Self {
            spec,
            dropped: 0,
            in_flight: VecDeque::new(),
            busy_until_ns: 0,
        }
    }

    pub fn send(&mut self, frames: Vec<CapturedFrame>, now_us: u64) {
        let now_ns = now_us * 1_000;
        let rate = self.spec.rate_mbps;
        for f in frames {
            let len = f.bytes.len() as u64;
            let start = self.busy_until_ns.max(now_ns);
            let backlog = (start - now_ns) * rate / 8_000;
            let down = self
                .spec
                .outage_us
                .is_some_and(|(from, to)| (from..to).contains(&now_us));
            if down || (self.spec.queue_bytes > 0 && backlog + len > self.spec.queue_bytes) {
                self.dropped += 1;
                continue;
            }
            self.busy_until_ns = start + len * 8_000 / rate;
            let at = self.busy_until_ns.div_ceil(1_000) + self.spec.delay_us;
            self.in_flight.push_back((at, f));
        }
    }

    pub fn next_arrival_us(&self) -> Option<u64> {
        self.in_flight.front().map(|(at, _)| *at)
    }

    pub fn deliver(&mut self, to: &NetStack, now_us: u64) {
        while self.in_flight.front().is_some_and(|(at, _)| *at <= now_us) {
            let (_, f) = self.in_flight.pop_front().unwrap();
            to.process_rx_batch(&[(f.meta, &f.bytes)], now_us);
        }
    }
}

/// Outcome of [`TwoNodeLink::bulk_over_path`]; the counters are the sender's.
#[derive(Clone, Debug)]
pub struct BulkRun {
    pub received: usize,
    /// From the accept to the last byte read.
    pub elapsed_us: u64,
    /// Sender frames the `a -> b` queue dropped.
    pub dropped: usize,
    pub max_adv_wnd: u32,
    pub retransmits: u32,
    pub recovery: RecoveryStats,
    pub events: Vec<LossEvent>,
}

impl BulkRun {
    pub fn goodput_mbps(&self) -> f64 {
        self.received as f64 * 8.0 / self.elapsed_us.max(1) as f64
    }
}
