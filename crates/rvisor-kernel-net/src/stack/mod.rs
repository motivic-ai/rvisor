//! Unified per-sandbox network stack (`NetStack`) integrating:
//! - `InterfaceTable` (`lo` + `eth0` addresses & routing table)
//! - Multi-core flow-hash-sharded [`TcpEngine`]
//! - Columnar [`UdpTable`] & [`IcmpEngine`]
//! - Bounded [`Ipv4Reassembler`]
//! - Per-sandbox egress port-block [`NatTable`] & in-stack [`DomainGuardrail`]
//! - Virtual NIC batch RX/TX with parked `rx_consumer_idx`
//! - T8 Transient/Durable snapshots, clone eager reset (Hazard B:F5.4), and M8 schema upgrades

pub mod harness;
pub mod snapshot;

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{DeferredActions, MsgFlags, Readiness, SandboxEpoch, SnapshotError, net_errno};
use crate::addr::{SandboxId, SandboxNetworkIdentity};
use crate::icmp::{IcmpEngine, IcmpIngressAction, IcmpRxMessage, IcmpSocketId};
use crate::iface::{ETH0_IFINDEX, InterfaceTable, LO_IFINDEX, RT_TABLE_LOCAL};
use crate::nat::{
    DomainGuardrail, DomainPolicy, EgressPortBlock, GuardrailVerdict, NatOutcome, NatTable,
};
use crate::procfs::{
    InterfaceCounters, SysctlConfig, format_proc_net_dev, format_proc_net_route,
    format_proc_net_tcp, format_proc_net_tcp6, format_proc_net_udp, format_proc_net_udp6,
};
use crate::tcp::{
    ConnHandle, DEFAULT_TCP_SHARDS, NetSchemaVersion, SocketAddr, TcpConfig, TcpEngine,
    TcpSocketId, TcpState,
};
use crate::udp::{UdpDeliverOutcome, UdpSocketId, UdpTable};
use crate::wire::icmp::{IcmpErrorKind, build_icmp_port_unreach_vec, parse_icmp_from_ip};
use crate::wire::ip::{
    IP_PROTO_ICMP, IP_PROTO_ICMPV6, IP_PROTO_TCP, IP_PROTO_UDP, IpAddrBytes, Ipv4Reassembler,
    parse_ip_packet,
};
use crate::wire::nic::{
    CapturedFrame, ChecksumMode, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_RX_CSUM,
    NIC_FLAG_TX_CSUM, NicFrameMeta, TxFrameSink, VecTxSink,
};
use crate::wire::tcp::parse_tcp_from_ip;
use crate::wire::udp::parse_udp_from_ip;

pub use harness::{
    LinkFault, PeerConnState, TEST_PEER_IPV4, TEST_PEER_IPV6, TcpHeaderSnapshot, TestNet,
    TwoNodeLink,
};
pub use snapshot::{NetStackSnapshot, SnapshotMode};

/// Complete per-sandbox network stack.
pub struct NetStack {
    iface: RwLock<InterfaceTable>,
    tcp: TcpEngine,
    udp: Mutex<UdpTable>,
    icmp: Mutex<IcmpEngine>,
    reasm: Mutex<Ipv4Reassembler>,
    nat: Mutex<NatTable>,
    guardrail: Mutex<DomainGuardrail>,
    sysctl: RwLock<SysctlConfig>,
    tx_queue: Mutex<VecDeque<CapturedFrame>>,
    lo_queue: Mutex<VecDeque<CapturedFrame>>,
    stats_lo: Mutex<InterfaceCounters>,
    stats_eth0: Mutex<InterfaceCounters>,
    sandbox_epoch: AtomicU64,
    rx_consumer_idx: AtomicU64,
    config: TcpConfig,
}

impl NetStack {
    /// Construct a new sandbox network stack from `identity`, shard count, and [`TcpConfig`].
    pub fn new(identity: SandboxNetworkIdentity, num_shards: usize, config: TcpConfig) -> Self {
        let iface = InterfaceTable::new_sandbox_default(identity, config.mtu);
        let tcp = TcpEngine::new(num_shards, 64, config);
        let udp = UdpTable::new(64, config.checksum);
        let icmp = IcmpEngine::new(16, config.checksum);
        let nat = NatTable::new(identity.local_ipv4);
        Self {
            iface: RwLock::new(iface),
            tcp,
            udp: Mutex::new(udp),
            icmp: Mutex::new(icmp),
            reasm: Mutex::new(Ipv4Reassembler::default()),
            nat: Mutex::new(nat),
            guardrail: Mutex::new(DomainGuardrail::default()),
            sysctl: RwLock::new(SysctlConfig::default()),
            tx_queue: Mutex::new(VecDeque::new()),
            lo_queue: Mutex::new(VecDeque::new()),
            stats_lo: Mutex::new(InterfaceCounters::default()),
            stats_eth0: Mutex::new(InterfaceCounters::default()),
            sandbox_epoch: AtomicU64::new(identity.epoch.raw().max(1)),
            rx_consumer_idx: AtomicU64::new(0),
            config,
        }
    }

    pub fn new_default(sandbox_id: SandboxId) -> Self {
        Self::new(
            SandboxNetworkIdentity::new_default(sandbox_id),
            DEFAULT_TCP_SHARDS,
            TcpConfig::default(),
        )
    }

    // ========================================================================
    // Identity, Epoch, Consumer Cursor & Configuration Accessors
    // ========================================================================

    pub fn identity(&self) -> SandboxNetworkIdentity {
        self.iface.read().unwrap().identity()
    }

    pub fn iface_table(&self) -> &RwLock<InterfaceTable> {
        &self.iface
    }

    pub fn tcp_engine(&self) -> &TcpEngine {
        &self.tcp
    }

    pub fn nat_table(&self) -> &Mutex<NatTable> {
        &self.nat
    }

    pub fn guardrail(&self) -> &Mutex<DomainGuardrail> {
        &self.guardrail
    }

    pub fn config(&self) -> TcpConfig {
        self.config
    }

    #[inline]
    pub fn sandbox_epoch(&self) -> SandboxEpoch {
        SandboxEpoch(self.sandbox_epoch.load(Ordering::Acquire))
    }

    /// Hazard B:F5.4 helper: returns `true` if the sandbox has been cloned since `observed_epoch`,
    /// signaling `epoll_wait` to rescan its interest set immediately.
    #[inline]
    pub fn epoll_needs_rescan(&self, observed_epoch: SandboxEpoch) -> bool {
        self.sandbox_epoch() != observed_epoch
    }

    /// Parked virtual NIC RX batch consumer index (persisted across snapshots & upgrades so
    /// resuming a moved/upgraded sandbox never double-processes a packet).
    #[inline]
    pub fn rx_consumer_idx(&self) -> u64 {
        self.rx_consumer_idx.load(Ordering::Acquire)
    }

    pub fn set_rx_consumer_idx(&self, idx: u64) {
        self.rx_consumer_idx.store(idx, Ordering::Release);
    }

    /// Register an egress port block for IPv4 NAT.
    pub fn add_egress_block(&self, block: EgressPortBlock) {
        self.nat.lock().unwrap().add_egress_block(block);
    }

    /// Live cross-region move helper: demotes old region blocks to existing-flows-only and
    /// activates `new_block` for new outbound flows.
    pub fn activate_new_region_egress_block(&self, new_block: EgressPortBlock) {
        self.nat
            .lock()
            .unwrap()
            .activate_new_region_block(new_block);
    }

    /// Register a dedicated public ingress IP bypassing egress NAT.
    pub fn add_dedicated_ingress_ip(&self, ip: IpAddr) {
        self.nat.lock().unwrap().add_dedicated_ingress_ip(ip);
    }

    /// Configure the in-stack egress domain guardrail policy.
    pub fn set_domain_policy(&self, policy: DomainPolicy) {
        self.guardrail.lock().unwrap().set_policy(policy);
    }

    pub fn get_sysctl(&self, path: &str) -> Option<String> {
        self.sysctl.read().unwrap().get_sysctl(path)
    }

    pub fn set_sysctl(&self, path: &str, value: &str) -> Result<(), Errno> {
        let mut sc = self.sysctl.write().unwrap();
        sc.set_sysctl(path, value)?;
        let (lo, hi) = sc.ip_local_port_range;
        let somaxconn = sc.somaxconn;
        drop(sc);
        self.tcp.set_local_port_range(lo, hi);
        self.tcp.set_somaxconn(somaxconn);
        self.udp.lock().unwrap().set_local_port_range(lo, hi);
        Ok(())
    }

    fn default_local_addrs(&self) -> (Ipv4Addr, [u8; 16]) {
        let id = self.iface.read().unwrap().identity();
        (id.local_ipv4, id.ipv6_addr.octets())
    }

    // ========================================================================
    // TCP Socket API
    // ========================================================================

    pub fn tcp_socket(&self, domain: u16) -> Result<TcpSocketId, Errno> {
        self.tcp.socket(domain)
    }

    pub fn tcp_bind(&self, sock: TcpSocketId, addr: SocketAddr) -> Result<SocketAddr, Errno> {
        self.tcp.bind(sock, addr)
    }

    pub fn tcp_listen(&self, sock: TcpSocketId, backlog: u32) -> Result<(), Errno> {
        self.tcp.listen(sock, backlog)
    }

    pub fn tcp_accept(&self, sock: TcpSocketId) -> Result<(TcpSocketId, SocketAddr), Errno> {
        self.tcp.accept(sock)
    }

    pub fn tcp_connect(
        &self,
        sock: TcpSocketId,
        remote: SocketAddr,
        now_us: u64,
    ) -> Result<(ConnHandle, DeferredActions), Errno> {
        let (v4, v6) = self.default_local_addrs();
        let mut sink = VecTxSink::new();
        let h = self.tcp.connect(sock, remote, v4, v6, now_us, &mut sink)?;
        let actions = self.route_emitted_frames(sink.frames, now_us);
        Ok((h, actions))
    }

    pub fn tcp_send(
        &self,
        sock: TcpSocketId,
        data: &[u8],
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        // Check in-stack egress domain guardrail for non-loopback flows!
        if let Some(h) = self.tcp.resolve_conn(sock) {
            let is_loopback = self
                .tcp
                .tuple_row(sock)
                .map(|t| t.remote_addr().is_loopback())
                .unwrap_or(false);
            if !is_loopback {
                let verdict = self
                    .guardrail
                    .lock()
                    .unwrap()
                    .inspect_outbound_bytes(h, data);
                if matches!(verdict, GuardrailVerdict::Denied(_)) {
                    let mut sink = VecTxSink::new();
                    let _ = self.tcp.close(sock, now_us, &mut sink);
                    let _ = self.route_emitted_frames(sink.frames, now_us);
                    return Err(Errno::EACCES);
                }
            }
        }
        let mut sink = VecTxSink::new();
        let n = self.tcp.send(sock, data, now_us, &mut sink)?;
        let actions = self.route_emitted_frames(sink.frames, now_us);
        Ok((n, actions))
    }

    pub fn tcp_recv(
        &self,
        sock: TcpSocketId,
        dst: &mut [u8],
        peek: bool,
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        let mut sink = VecTxSink::new();
        let n = self.tcp.recv(sock, dst, peek, now_us, &mut sink)?;
        let actions = self.route_emitted_frames(sink.frames, now_us);
        Ok((n, actions))
    }

    pub fn tcp_shutdown(
        &self,
        sock: TcpSocketId,
        shut_rd: bool,
        shut_wr: bool,
        now_us: u64,
    ) -> Result<DeferredActions, Errno> {
        let mut sink = VecTxSink::new();
        let mut actions = self
            .tcp
            .shutdown(sock, shut_rd, shut_wr, now_us, &mut sink)?;
        actions.extend(self.route_emitted_frames(sink.frames, now_us));
        Ok(actions)
    }

    pub fn tcp_close(&self, sock: TcpSocketId, now_us: u64) -> Result<DeferredActions, Errno> {
        if let Some(h) = self.tcp.resolve_conn(sock) {
            self.guardrail.lock().unwrap().remove_flow(h);
        }
        let mut sink = VecTxSink::new();
        let mut actions = self.tcp.close(sock, now_us, &mut sink)?;
        actions.extend(self.route_emitted_frames(sink.frames, now_us));
        Ok(actions)
    }

    pub fn tcp_setsockopt(
        &self,
        sock: TcpSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
        now_us: u64,
    ) -> Result<DeferredActions, Errno> {
        let mut sink = VecTxSink::new();
        self.tcp
            .setsockopt(sock, level, optname, val, now_us, &mut sink)?;
        Ok(self.route_emitted_frames(sink.frames, now_us))
    }

    pub fn tcp_getsockopt(
        &self,
        sock: TcpSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
        now_us: u64,
    ) -> Result<usize, Errno> {
        self.tcp.getsockopt(sock, level, optname, out, now_us)
    }

    pub fn tcp_state(&self, sock: TcpSocketId) -> Option<TcpState> {
        self.tcp.state(sock)
    }

    pub fn tcp_poll_readiness(&self, sock: TcpSocketId) -> Readiness {
        self.tcp.poll_readiness(sock)
    }

    pub fn tcp_getsockname(&self, sock: TcpSocketId) -> Result<SocketAddr, Errno> {
        self.tcp.getsockname(sock)
    }

    pub fn tcp_getpeername(&self, sock: TcpSocketId) -> Result<SocketAddr, Errno> {
        self.tcp.getpeername(sock)
    }

    pub fn tcp_unread_bytes(&self, sock: TcpSocketId) -> Result<usize, Errno> {
        self.tcp.unread_bytes(sock)
    }

    // ========================================================================
    // UDP & ICMP Socket API
    // ========================================================================

    pub fn udp_socket(&self, domain: u16) -> Result<UdpSocketId, Errno> {
        self.udp.lock().unwrap().socket(domain)
    }

    pub fn udp_bind(&self, id: UdpSocketId, addr: SocketAddr) -> Result<SocketAddr, Errno> {
        self.udp.lock().unwrap().bind(id, addr)
    }

    pub fn udp_connect(&self, id: UdpSocketId, peer: SocketAddr) -> Result<(), Errno> {
        let (v4, v6) = self.default_local_addrs();
        self.udp.lock().unwrap().connect(id, peer, v4, v6)
    }

    pub fn udp_sendto(
        &self,
        id: UdpSocketId,
        payload: &[u8],
        dest: Option<SocketAddr>,
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        let (v4, v6) = self.default_local_addrs();
        let mut sink = VecTxSink::new();
        let n = self
            .udp
            .lock()
            .unwrap()
            .sendto(id, payload, dest, v4, v6, &mut sink)?;
        let actions = self.route_emitted_frames(sink.frames, now_us);
        Ok((n, actions))
    }

    pub fn udp_recvfrom(
        &self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, SocketAddr, MsgFlags), Errno> {
        self.udp.lock().unwrap().recvfrom(id, dst, flags)
    }

    pub fn udp_setsockopt(
        &self,
        id: UdpSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
    ) -> Result<(), Errno> {
        self.udp.lock().unwrap().setsockopt(id, level, optname, val)
    }

    pub fn udp_getsockopt(
        &self,
        id: UdpSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
    ) -> Result<usize, Errno> {
        self.udp.lock().unwrap().getsockopt(id, level, optname, out)
    }

    pub fn udp_poll_readiness(&self, id: UdpSocketId) -> Readiness {
        self.udp.lock().unwrap().poll_readiness(id)
    }

    pub fn udp_getsockname(&self, id: UdpSocketId) -> Result<SocketAddr, Errno> {
        self.udp.lock().unwrap().getsockname(id)
    }

    pub fn udp_getpeername(&self, id: UdpSocketId) -> Result<SocketAddr, Errno> {
        self.udp.lock().unwrap().getpeername(id)
    }

    pub fn udp_unread_bytes(&self, id: UdpSocketId) -> Result<usize, Errno> {
        self.udp.lock().unwrap().unread_bytes(id)
    }

    pub fn udp_pmtu(&self, id: UdpSocketId) -> Option<u16> {
        self.udp.lock().unwrap().pmtu(id)
    }

    pub fn udp_close(&self, id: UdpSocketId) -> Result<(), Errno> {
        self.udp.lock().unwrap().close(id)
    }

    pub fn icmp_socket(&self, domain: u16) -> Result<IcmpSocketId, Errno> {
        self.icmp.lock().unwrap().socket(domain)
    }

    pub fn icmp_bind(
        &self,
        id: IcmpSocketId,
        local_ip: IpAddrBytes,
        echo_id: u16,
    ) -> Result<u16, Errno> {
        self.icmp.lock().unwrap().bind(id, local_ip, echo_id)
    }

    pub fn icmp_send_echo(
        &self,
        id: IcmpSocketId,
        dst_ip: IpAddrBytes,
        echo_seq: u16,
        payload: &[u8],
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        let (v4, v6) = self.default_local_addrs();
        let mut sink = VecTxSink::new();
        let n = self
            .icmp
            .lock()
            .unwrap()
            .send_echo(id, dst_ip, echo_seq, payload, v4, v6, &mut sink)?;
        let actions = self.route_emitted_frames(sink.frames, now_us);
        Ok((n, actions))
    }

    pub fn icmp_recv_echo(&self, id: IcmpSocketId) -> Result<IcmpRxMessage, Errno> {
        self.icmp.lock().unwrap().recv_echo(id)
    }

    pub fn icmp_getsockname(&self, id: IcmpSocketId) -> Result<SocketAddr, Errno> {
        self.icmp.lock().unwrap().getsockname(id)
    }

    pub fn icmp_poll_readiness(&self, id: IcmpSocketId) -> Readiness {
        self.icmp.lock().unwrap().poll_readiness(id)
    }

    pub fn icmp_unread_bytes(&self, id: IcmpSocketId) -> Result<usize, Errno> {
        self.icmp.lock().unwrap().unread_bytes(id)
    }

    pub fn icmp_close(&self, id: IcmpSocketId) -> Result<(), Errno> {
        self.icmp.lock().unwrap().close(id)
    }

    /// Returns `true` if external outbound frames are currently queued for virtual NIC TX drain.
    pub fn has_pending_tx(&self) -> bool {
        !self.tx_queue.lock().unwrap().is_empty()
    }

    // ========================================================================
    // Virtual NIC Batch RX / TX & Loopback Delivery
    // ========================================================================

    /// Ingest a batch of virtual NIC frames, running inbound NAT, IPv4 fragment reassembly,
    /// L4 demux (with GRO/ACK coalescing), and advancing `rx_consumer_idx` strictly at the
    /// batch boundary.
    pub fn process_rx_batch(
        &self,
        frames: &[(NicFrameMeta, &[u8])],
        now_us: u64,
    ) -> (usize, DeferredActions) {
        let mut actions = DeferredActions::new();
        let mut tx_sink = VecTxSink::new();
        let batch_mode = frames.len() > 1;

        for &(meta, raw) in frames {
            self.process_single_rx(
                meta,
                raw,
                false,
                now_us,
                &mut tx_sink,
                &mut actions,
                batch_mode,
            );
        }

        // Flush any coalesced batch ACKs before finishing batch!
        if batch_mode {
            self.tcp.flush_all_pending_tx(now_us, &mut tx_sink);
        }

        // Advance rx_consumer_idx cleanly at batch boundary.
        self.rx_consumer_idx
            .fetch_add(frames.len() as u64, Ordering::Release);

        actions.extend(self.route_emitted_frames(tx_sink.frames, now_us));
        (frames.len(), actions)
    }

    /// Drain all queued outbound external TX frames into `sink` (zero-copy when pending in TCP shards).
    pub fn drain_tx_batch(
        &self,
        sink: &mut impl TxFrameSink,
        now_us: u64,
    ) -> (usize, DeferredActions) {
        let mut staged = VecTxSink::new();
        self.tcp.flush_all_pending_tx(now_us, &mut staged);
        let actions = self.route_emitted_frames(staged.frames, now_us);

        let mut drained = 0usize;
        let mut q = self.tx_queue.lock().unwrap();
        while let Some(frame) = q.pop_front() {
            let ok = sink.emit_in_place(frame.meta, frame.bytes.len(), |dst| {
                dst.copy_from_slice(&frame.bytes);
            });
            if !ok {
                q.push_front(frame);
                break;
            }
            drained += 1;
        }
        (drained, actions)
    }

    /// Advance all TCP/reassembly timers at `now_us`.
    pub fn poll_timers(&self, now_us: u64) -> DeferredActions {
        self.reasm.lock().unwrap().expire(now_us);
        let mut actions = DeferredActions::new();
        let mut sink = VecTxSink::new();
        self.tcp.poll_all_timers(now_us, &mut sink, &mut actions);
        actions.extend(self.route_emitted_frames(sink.frames, now_us));
        actions
    }

    pub fn next_timer_deadline_us(&self) -> Option<u64> {
        self.tcp.next_timer_deadline_us()
    }

    /// Route emitted frames: loopback destinations loop immediately into RX; external frames
    /// pass through egress port-block NAT (when configured) and enqueue onto `tx_queue`.
    fn route_emitted_frames(&self, frames: Vec<CapturedFrame>, now_us: u64) -> DeferredActions {
        let mut actions = DeferredActions::new();
        let mut loopback_frames = Vec::new();

        for mut frame in frames {
            let dst_is_local = self.is_frame_dst_local(&frame.bytes);
            if dst_is_local {
                {
                    let mut st = self.stats_lo.lock().unwrap();
                    st.tx_packets += 1;
                    st.tx_bytes += frame.bytes.len() as u64;
                }
                loopback_frames.push(frame);
            } else {
                // Apply egress port-block NAT if blocks are configured (skipped on dedicated ingress / IPv6).
                let nat_active = !self.nat.lock().unwrap().blocks().is_empty();
                let mut drop_frame = false;
                if nat_active {
                    match self.nat.lock().unwrap().translate_outbound(
                        &mut frame.bytes,
                        &mut frame.meta,
                        now_us,
                    ) {
                        NatOutcome::Translated { .. } | NatOutcome::Bypassed => {}
                        NatOutcome::NoAvailablePort
                        | NatOutcome::NoMapping
                        | NatOutcome::Malformed => {
                            drop_frame = true;
                        }
                    }
                }
                if !drop_frame {
                    {
                        let mut st = self.stats_eth0.lock().unwrap();
                        st.tx_packets += 1;
                        st.tx_bytes += frame.bytes.len() as u64;
                    }
                    self.tx_queue.lock().unwrap().push_back(frame);
                } else {
                    self.stats_eth0.lock().unwrap().tx_drop += 1;
                }
            }
        }

        // Deliver loopback frames iteratively (bounded depth to prevent infinite loops).
        if !loopback_frames.is_empty() {
            self.lo_queue.lock().unwrap().extend(loopback_frames);
            for _ in 0..64 {
                let next = self.lo_queue.lock().unwrap().pop_front();
                let Some(lo_frame) = next else {
                    break;
                };
                let mut lo_tx = VecTxSink::new();
                self.process_single_rx(
                    lo_frame.meta,
                    &lo_frame.bytes,
                    true,
                    now_us,
                    &mut lo_tx,
                    &mut actions,
                    false,
                );
                if !lo_tx.frames.is_empty() {
                    for reply in lo_tx.frames {
                        if self.is_frame_dst_local(&reply.bytes) {
                            self.lo_queue.lock().unwrap().push_back(reply);
                        } else {
                            self.tx_queue.lock().unwrap().push_back(reply);
                        }
                    }
                }
            }
        }

        actions
    }

    fn is_frame_dst_local(&self, frame: &[u8]) -> bool {
        if frame.len() < 20 {
            return false;
        }
        let dst_ip = match frame[0] >> 4 {
            4 => IpAddr::V4(Ipv4Addr::new(frame[16], frame[17], frame[18], frame[19])),
            6 if frame.len() >= 40 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(&frame[24..40]);
                IpAddr::V6(std::net::Ipv6Addr::from(b))
            }
            _ => return false,
        };
        if dst_ip.is_loopback() {
            return true;
        }
        let tbl = self.iface.read().unwrap();
        tbl.lookup_route(dst_ip)
            .map(|r| r.table == RT_TABLE_LOCAL)
            .unwrap_or(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn process_single_rx(
        &self,
        meta: NicFrameMeta,
        raw: &[u8],
        from_loopback: bool,
        now_us: u64,
        tx_sink: &mut VecTxSink,
        actions: &mut DeferredActions,
        batch_mode: bool,
    ) {
        if from_loopback {
            let mut st = self.stats_lo.lock().unwrap();
            st.rx_packets += 1;
            st.rx_bytes += raw.len() as u64;
        } else {
            let mut st = self.stats_eth0.lock().unwrap();
            st.rx_packets += 1;
            st.rx_bytes += raw.len() as u64;
        }

        // Run inbound NAT translation if external IPv4 packet and NAT blocks exist.
        let mut owned_buf: Option<Vec<u8>> = None;
        let dedicated_ingress = meta.has_flag(NIC_FLAG_DEDICATED_INGRESS);
        if !from_loopback && !dedicated_ingress && raw.len() >= 20 && (raw[0] >> 4) == 4 {
            let has_nat_blocks = !self.nat.lock().unwrap().blocks().is_empty();
            if has_nat_blocks {
                let dst_v4 = Ipv4Addr::new(raw[16], raw[17], raw[18], raw[19]);
                let local_v4 = self.nat.lock().unwrap().local_ipv4();
                let is_ded = self
                    .nat
                    .lock()
                    .unwrap()
                    .is_dedicated_ingress_ip(IpAddr::V4(dst_v4));
                if dst_v4 != local_v4 && !dst_v4.is_loopback() && !is_ded {
                    let mut copy = raw.to_vec();
                    let outcome = self
                        .nat
                        .lock()
                        .unwrap()
                        .translate_inbound(&mut copy, &meta, now_us);
                    match outcome {
                        NatOutcome::Translated { .. } | NatOutcome::Bypassed => {
                            owned_buf = Some(copy);
                        }
                        NatOutcome::NoMapping
                        | NatOutcome::Malformed
                        | NatOutcome::NoAvailablePort => {
                            self.stats_eth0.lock().unwrap().rx_drop += 1;
                            return;
                        }
                    }
                }
            }
        }

        let frame_slice = owned_buf.as_deref().unwrap_or(raw);
        let csum_mode =
            if meta.has_flag(NIC_FLAG_RX_CSUM) || self.config.checksum == ChecksumMode::Offloaded {
                ChecksumMode::Offloaded
            } else {
                ChecksumMode::Software
            };

        let Some(ip) = parse_ip_packet(frame_slice, csum_mode) else {
            return;
        };

        // Handle IPv4 fragment reassembly!
        let reassembled;
        let (ip_pkt, full_frame) = if ip.version == 4
            && (ip.more_fragments || ip.frag_offset_bytes > 0)
        {
            let Some(complete) = self.reasm.lock().unwrap().insert(frame_slice, &ip, now_us) else {
                return;
            };
            reassembled = complete;
            let Some(reparsed) = parse_ip_packet(&reassembled, csum_mode) else {
                return;
            };
            (reparsed, reassembled.as_slice())
        } else {
            (ip, frame_slice)
        };

        match ip_pkt.protocol {
            IP_PROTO_TCP => {
                let Some(seg) = parse_tcp_from_ip(&ip_pkt, csum_mode) else {
                    return;
                };
                self.tcp.on_tcp_segment(
                    &seg,
                    dedicated_ingress,
                    now_us,
                    tx_sink,
                    actions,
                    batch_mode,
                );
            }
            IP_PROTO_UDP => {
                let Some(dgram) = parse_udp_from_ip(&ip_pkt, csum_mode) else {
                    return;
                };
                let res = self.udp.lock().unwrap().on_udp_datagram(&dgram, actions);
                if res == UdpDeliverOutcome::PortUnreachable
                    && !dgram.dst_ip.is_non_unicast()
                    && !dgram.src_ip.is_non_unicast()
                {
                    let err_pkt = build_icmp_port_unreach_vec(
                        &dgram.dst_ip,
                        &dgram.src_ip,
                        full_frame,
                        self.config.checksum,
                    );
                    let mut nic_flags = 0u16;
                    if self.config.checksum == ChecksumMode::Offloaded {
                        nic_flags |= NIC_FLAG_TX_CSUM;
                    }
                    if !from_loopback {
                        nic_flags |= NIC_FLAG_EGRESS;
                    }
                    let fm = NicFrameMeta::new(nic_flags, 0, err_pkt.len() as u32);
                    tx_sink.emit_in_place(fm, err_pkt.len(), |b| b.copy_from_slice(&err_pkt));
                }
            }
            IP_PROTO_ICMP | IP_PROTO_ICMPV6 => {
                let Some(pkt) = parse_icmp_from_ip(&ip_pkt, csum_mode) else {
                    return;
                };
                let action = self
                    .icmp
                    .lock()
                    .unwrap()
                    .on_icmp_packet(&pkt, tx_sink, actions);
                if let IcmpIngressAction::PropagateError { kind, quoted } = action {
                    self.propagate_icmp_error(kind, quoted, now_us, tx_sink, actions);
                }
            }
            _ => {}
        }
    }

    fn propagate_icmp_error(
        &self,
        kind: IcmpErrorKind,
        quoted: crate::wire::icmp::QuotedFlow,
        now_us: u64,
        tx_sink: &mut VecTxSink,
        actions: &mut DeferredActions,
    ) {
        let errno = match kind {
            IcmpErrorKind::PortUnreachable => net_errno::ECONNREFUSED,
            IcmpErrorKind::HostUnreachable => net_errno::EHOSTUNREACH,
            IcmpErrorKind::NetUnreachable => net_errno::ENETUNREACH,
            IcmpErrorKind::PacketTooBig { .. } => net_errno::EMSGSIZE,
            IcmpErrorKind::TimeExceeded => net_errno::EHOSTUNREACH,
        };

        match quoted.inner_proto {
            IP_PROTO_TCP => {
                if let IcmpErrorKind::PacketTooBig { mtu } = kind {
                    self.tcp.on_icmp_packet_too_big(
                        &quoted.inner_src_ip,
                        quoted.inner_src_port,
                        &quoted.inner_dst_ip,
                        quoted.inner_dst_port,
                        mtu,
                        now_us,
                        tx_sink,
                    );
                } else {
                    self.tcp.on_icmp_unreachable(
                        &quoted.inner_src_ip,
                        quoted.inner_src_port,
                        &quoted.inner_dst_ip,
                        quoted.inner_dst_port,
                        errno,
                        actions,
                    );
                }
            }
            IP_PROTO_UDP => {
                let new_pmtu = match kind {
                    IcmpErrorKind::PacketTooBig { mtu } => Some(mtu),
                    _ => None,
                };
                self.udp.lock().unwrap().on_icmp_error(
                    &quoted.inner_src_ip,
                    quoted.inner_src_port,
                    &quoted.inner_dst_ip,
                    quoted.inner_dst_port,
                    errno,
                    new_pmtu,
                    actions,
                );
            }
            _ => {}
        }
    }

    // ========================================================================
    // T8 Snapshots, Restore, Clone Reset (Hazard B:F5.4) & M8 Schema Upgrades
    // ========================================================================

    /// Capture a transient snapshot (live move / blue-green upgrade) preserving CoW extent handles
    /// and exact parked `rx_consumer_idx`.
    pub fn snapshot_transient(&self) -> NetStackSnapshot {
        self.capture_snapshot(SnapshotMode::Transient)
    }

    /// Capture a durable snapshot marking transient TLS/secret metadata stripped.
    pub fn snapshot_durable(&self) -> NetStackSnapshot {
        self.capture_snapshot(SnapshotMode::Durable)
    }

    fn capture_snapshot(&self, mode: SnapshotMode) -> NetStackSnapshot {
        let tcp = self.tcp.snapshot_full();
        let udp = self.udp.lock().unwrap().snapshot();
        let icmp = self.icmp.lock().unwrap().snapshot();
        let iface = self.iface.read().unwrap().snapshot();
        let nat = self.nat.lock().unwrap().snapshot();
        let guardrail_policy = self.guardrail.lock().unwrap().policy().clone();
        let sysctl = *self.sysctl.read().unwrap();
        let (schema_version, v3_activated) = self.tcp.schema_version();
        NetStackSnapshot {
            mode,
            transient_secrets_stripped: mode == SnapshotMode::Durable,
            schema_version,
            v3_activated,
            sandbox_epoch: self.sandbox_epoch(),
            rx_consumer_idx: self.rx_consumer_idx(),
            iface,
            nat,
            guardrail_policy,
            sysctl,
            tcp,
            udp,
            icmp,
        }
    }

    /// Restore a [`NetStack`] from a transient or durable [`NetStackSnapshot`].
    pub fn restore_snapshot(
        snap: &NetStackSnapshot,
        config: TcpConfig,
    ) -> Result<Self, SnapshotError> {
        let iface = InterfaceTable::restore_resume(&snap.iface);
        let tcp = TcpEngine::restore_from_snapshot(&snap.tcp, config)?;
        let udp = UdpTable::restore(&snap.udp, config.checksum)?;
        let icmp = IcmpEngine::restore(&snap.icmp, config.checksum)?;
        let nat = NatTable::restore(&snap.nat)?;

        Ok(Self {
            iface: RwLock::new(iface),
            tcp,
            udp: Mutex::new(udp),
            icmp: Mutex::new(icmp),
            reasm: Mutex::new(Ipv4Reassembler::default()),
            nat: Mutex::new(nat),
            guardrail: Mutex::new(DomainGuardrail::new(snap.guardrail_policy.clone())),
            sysctl: RwLock::new(snap.sysctl),
            tx_queue: Mutex::new(VecDeque::new()),
            lo_queue: Mutex::new(VecDeque::new()),
            stats_lo: Mutex::new(InterfaceCounters::default()),
            stats_eth0: Mutex::new(InterfaceCounters::default()),
            sandbox_epoch: AtomicU64::new(snap.sandbox_epoch.raw()),
            rx_consumer_idx: AtomicU64::new(snap.rx_consumer_idx),
            config,
        })
    }

    /// Clone a restored sandbox (Hazard B:F5.4):
    /// 1. Renumbers `eth0` IPv6 & MAC via `InterfaceTable::renumber_for_clone(new_sandbox_id)`.
    /// 2. Bumps `sandbox_epoch`.
    /// 3. Eagerly resets all inherited active/connecting/closing TCP connections with `ECONNRESET`
    ///    and emits `EPOLLERR | EPOLLHUP` wake events.
    /// 4. Keeps all **listening TCP sockets**, **UDP sockets**, and **ICMP sockets** intact!
    pub fn on_clone(&self, new_sandbox_id: SandboxId) -> (usize, DeferredActions) {
        let new_epoch = {
            let mut tbl = self.iface.write().unwrap();
            tbl.renumber_for_clone(new_sandbox_id);
            let cur = self.sandbox_epoch.load(Ordering::Acquire);
            let next = cur.max(tbl.identity().epoch.raw()).saturating_add(1);
            self.sandbox_epoch.store(next, Ordering::Release);
            SandboxEpoch(next)
        };
        self.nat.lock().unwrap().reset_for_clone();
        self.guardrail.lock().unwrap().clear_flows();
        self.tcp.on_clone(new_epoch)
    }

    // M8 Chained Schema Upgrades & Pre-Activation Rollback:

    pub fn schema_version(&self) -> (NetSchemaVersion, bool) {
        self.tcp.schema_version()
    }

    pub fn upgrade_v1_to_v2(&self) -> Result<(), Errno> {
        self.tcp.upgrade_v1_to_v2()
    }

    pub fn upgrade_v2_to_v3(&self) -> Result<usize, Errno> {
        self.tcp.upgrade_v2_to_v3()
    }

    pub fn activate_v3(&self) -> Result<(), Errno> {
        self.tcp.activate_v3()
    }

    pub fn rollback_v3_to_v2(&self) -> Result<(), Errno> {
        self.tcp.rollback_v3_to_v2()
    }

    // ========================================================================
    // `/proc/net/*` Snapshot Formatters
    // ========================================================================

    pub fn proc_net_tcp(&self) -> String {
        format_proc_net_tcp(&self.tcp.collect_proc_entries())
    }

    pub fn proc_net_tcp6(&self) -> String {
        format_proc_net_tcp6(&self.tcp.collect_proc_entries())
    }

    pub fn proc_net_udp(&self) -> String {
        format_proc_net_udp(&self.udp.lock().unwrap().collect_proc_entries())
    }

    pub fn proc_net_udp6(&self) -> String {
        format_proc_net_udp6(&self.udp.lock().unwrap().collect_proc_entries())
    }

    pub fn proc_net_dev(&self) -> String {
        let tbl = self.iface.read().unwrap();
        let lo = *self.stats_lo.lock().unwrap();
        let eth0 = *self.stats_eth0.lock().unwrap();
        format_proc_net_dev(tbl.interfaces(), &[(LO_IFINDEX, lo), (ETH0_IFINDEX, eth0)])
    }

    pub fn proc_net_route(&self) -> String {
        let tbl = self.iface.read().unwrap();
        format_proc_net_route(tbl.routes(), tbl.interfaces())
    }
}
