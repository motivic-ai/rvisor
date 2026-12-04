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
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{DeferredActions, MsgFlags, Readiness, SandboxEpoch, SnapshotError, net_errno};
use crate::addr::{JobId, SandboxNetworkIdentity};
use crate::icmp::{IcmpEngine, IcmpIngressAction, IcmpRxMessage, IcmpSocketId};
use crate::iface::{ETH0_IFINDEX, InterfaceTable, LO_IFINDEX, RT_TABLE_LOCAL, RT_TABLE_MAIN};
use crate::nat::{
    DomainGuardrail, DomainPolicy, EgressPortBlock, GuardrailStage, NatOutcome, NatTable,
    PendingTxTake,
};
use crate::procfs::{
    InterfaceCounters, SysctlConfig, format_proc_net_dev, format_proc_net_route,
    format_proc_net_tcp, format_proc_net_tcp6, format_proc_net_udp, format_proc_net_udp6,
};
use crate::tcp::{
    CacheAligned, ConnHandle, DEFAULT_TCP_SHARDS, NetSchemaVersion, SocketAddr, TcpConfig,
    TcpEngine, TcpSocketId, TcpState,
};
use crate::udp::{
    UdpDeliverOutcome, UdpQueuedError, UdpRecvMeta, UdpSendOverrides, UdpSocketId, UdpTable,
};
use crate::wire::icmp::{
    ICMPV4_CODE_PORT_UNREACH, ICMPV4_DEST_UNREACH, ICMPV6_CODE_PORT_UNREACH, ICMPV6_DEST_UNREACH,
    IcmpErrorKind, ParsedIcmpPacket, icmp_packet_len, parse_icmp_from_ip, write_ip_icmp_into,
};
use crate::wire::ip::{
    IP_PROTO_ICMP, IP_PROTO_ICMPV6, IP_PROTO_TCP, IP_PROTO_UDP, IpAddrBytes, Ipv4Reassembler,
    flow_hash_from_tuple, parse_ip_packet,
};
use crate::wire::nic::{
    CapturedFrame, ChecksumMode, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_RX_CSUM,
    NIC_FLAG_TX_CSUM, NicFrameMeta, TxFrameSink,
};
use crate::wire::tcp::{TCP_RST, parse_tcp_from_ip};
use crate::wire::udp::parse_udp_from_ip;

pub use harness::{
    BulkRun, EmulatedPath, LinkFault, PathSpec, PeerConnState, TEST_PEER_IPV4, TEST_PEER_IPV6,
    TcpHeaderSnapshot, TestNet, TwoNodeLink,
};
pub use snapshot::{NetStackSnapshot, SnapshotMode};

/// Routes each frame the moment it is emitted, so the frames of one flow reach `tx_queue`
/// and `lo_shards` in the order they were produced under its shard (or UDP/ICMP) lock.
struct StackTx<'a> {
    stack: &'a NetStack,
    now_us: u64,
    /// Bitmask of `lo_shards` indices that received at least one frame during `emit`.
    looped_shards: u64,
}

impl TxFrameSink for StackTx<'_> {
    #[inline]
    fn emit_in_place<F>(&mut self, meta: NicFrameMeta, len: usize, writer: F) -> bool
    where
        F: FnOnce(&mut [u8]),
    {
        let mut bytes = vec![0u8; len];
        writer(&mut bytes);
        if let Some(lo_shard) = self
            .stack
            .route_frame(CapturedFrame { meta, bytes }, self.now_us)
        {
            self.looped_shards |= 1u64 << lo_shard;
        }
        true
    }
}

/// Per-flow-shard loopback queue and drainer lock.
///
/// Lock ordering: `drain_lock` is ONLY acquired outside all TCP/UDP/ICMP shard locks (at most one
/// `drain_lock` held per thread at a time), while `queue` is a leaf lock acquired briefly under
/// either an emitting shard lock or `drain_lock`. This guarantees strict per-flow FIFO delivery
/// under concurrent callers while allowing distinct loopback flows to drain in parallel with zero
/// deadlock risk.
struct LoShard {
    drain_lock: Mutex<()>,
    queue: Mutex<VecDeque<CapturedFrame>>,
}

impl LoShard {
    fn new() -> Self {
        Self {
            drain_lock: Mutex::new(()),
            queue: Mutex::new(VecDeque::new()),
        }
    }
}

/// Frames `tx_queue` holds before it drops new ones at the tail (Linux's `txqueuelen` for
/// `eth0` is 1000). Frames are at most one MTU (GSO is off by default), so this bounds the queue
/// at about 6 MiB. It holds one connection's whole send window (`max_sndbuf`, 4 MiB) at the
/// smallest MSS the stack uses (1220 B, IPv6 minimum MTU: 3438 frames) behind a full NIC ring,
/// so a stack with a draining NIC does not drop on that path.
pub const TX_QUEUE_MAX_FRAMES: usize = 4096;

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
    tx_queue_limit: AtomicUsize,
    lo_shards: Vec<CacheAligned<LoShard>>,
    lo_shard_mask: usize,
    stats_lo: Mutex<InterfaceCounters>,
    stats_eth0: Mutex<InterfaceCounters>,
    sandbox_epoch: AtomicU64,
    rx_consumer_idx: AtomicU64,
    config: TcpConfig,
}

impl NetStack {
    fn build_lo_shards(num_shards: usize) -> (Vec<CacheAligned<LoShard>>, usize) {
        let count = num_shards.next_power_of_two().clamp(1, 64);
        let shards = (0..count)
            .map(|_| CacheAligned::new(LoShard::new()))
            .collect();
        (shards, count - 1)
    }

    /// Construct a new sandbox network stack from `identity`, shard count, and [`TcpConfig`].
    pub fn new(identity: SandboxNetworkIdentity, num_shards: usize, config: TcpConfig) -> Self {
        let iface = InterfaceTable::new_sandbox_default(identity, config.mtu);
        let tcp = TcpEngine::new(num_shards, 64, config);
        let udp = UdpTable::new(64, config.checksum);
        let icmp = IcmpEngine::new(16, config.checksum);
        let nat = NatTable::new(identity.local_ipv4);
        let (lo_shards, lo_shard_mask) = Self::build_lo_shards(tcp.num_shards());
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
            tx_queue_limit: AtomicUsize::new(TX_QUEUE_MAX_FRAMES),
            lo_shards,
            lo_shard_mask,
            stats_lo: Mutex::new(InterfaceCounters::default()),
            stats_eth0: Mutex::new(InterfaceCounters::default()),
            sandbox_epoch: AtomicU64::new(identity.epoch.raw().max(1)),
            rx_consumer_idx: AtomicU64::new(0),
            config,
        }
    }

    pub fn new_default(job_id: JobId) -> Self {
        Self::new(
            SandboxNetworkIdentity::new_default(job_id),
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

    pub fn tcp_set_inode(&self, sock: TcpSocketId, inode: u64) {
        self.tcp.set_inode(sock, inode);
    }

    pub fn tcp_bind(&self, sock: TcpSocketId, addr: SocketAddr) -> Result<SocketAddr, Errno> {
        self.tcp.bind(sock, addr)
    }

    pub fn tcp_listen(&self, sock: TcpSocketId, backlog: u32) -> Result<(), Errno> {
        self.tcp.listen(sock, backlog)
    }

    /// [`TcpEngine::listen_any_destination`]. Not reachable from guest syscalls.
    pub fn tcp_listen_any_destination(&self, sock: TcpSocketId, backlog: u32) -> Result<(), Errno> {
        self.tcp.listen_any_destination(sock, backlog)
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
        self.require_route(remote.ip)?;
        let (v4, v6) = self.default_local_addrs();
        let (h, actions) = self.with_tx(now_us, |tx| {
            self.tcp.connect(sock, remote, v4, v6, now_us, tx)
        });
        Ok((h?, actions))
    }

    pub fn tcp_disconnect_failed_connect(&self, sock: TcpSocketId) -> Option<ConnHandle> {
        let h = self.tcp.disconnect_failed_connect(sock);
        if let Some(h) = h {
            self.guardrail.lock().unwrap().remove_flow(h);
        }
        h
    }

    /// Flush any guardrail-buffered outbound prefix for an `Allowed` flow `h` through TCP.
    ///
    /// Returns `Ok(true)` if the entire buffered prefix was accepted by TCP, `Ok(false)` if
    /// TCP stopped early (e.g. `EAGAIN`) with the unsent remainder re-queued inside the
    /// guardrail flow state (or another thread is currently flushing `h`), or `Err(e)` on a
    /// fatal TCP error.
    fn flush_guardrail_pending(
        &self,
        sock: TcpSocketId,
        h: ConnHandle,
        now_us: u64,
        all_actions: &mut DeferredActions,
    ) -> Result<bool, Errno> {
        let buf = match self.guardrail.lock().unwrap().take_pending_tx(h) {
            PendingTxTake::Empty => return Ok(true),
            PendingTxTake::InProgress => return Ok(false),
            PendingTxTake::Taken(buf) => buf,
        };
        let mut sent = 0usize;
        let mut last_err = None;
        while sent < buf.len() {
            let (res, actions) =
                self.with_tx(now_us, |tx| self.tcp.send(sock, &buf[sent..], now_us, tx));
            all_actions.extend(actions);
            match res {
                Ok(0) => break,
                Ok(n) => sent += n,
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
        if sent < buf.len() {
            if let Some(e) = last_err
                && e != Errno::EAGAIN
            {
                self.guardrail.lock().unwrap().remove_flow(h);
                return Err(e);
            }
            self.guardrail
                .lock()
                .unwrap()
                .finish_pending_tx(h, buf[sent..].to_vec());
            return Ok(false);
        }
        self.guardrail
            .lock()
            .unwrap()
            .finish_pending_tx(h, Vec::new());
        Ok(true)
    }

    /// Attempt to flush any guardrail-buffered outbound prefixes for `Allowed` flows whose
    /// initial flush stopped early on TCP `EAGAIN` (e.g. small `SO_SNDBUF`).
    ///
    /// Fast path is `O(1)` when no flow holds pending bytes. Never holds the guardrail lock
    /// across TCP shard locks.
    pub fn flush_all_guardrail_pending(&self, now_us: u64) -> DeferredActions {
        let handles = {
            let g = self.guardrail.lock().unwrap();
            if !g.has_pending_tx() {
                return DeferredActions::new();
            }
            g.pending_tx_handles()
        };
        let mut actions = DeferredActions::new();
        for h in handles {
            let _ = self.flush_guardrail_pending(TcpSocketId::Conn(h), h, now_us, &mut actions);
        }
        actions
    }

    /// Remove guardrail state for TCP flows that have transitioned to `Closed` or been freed
    /// (e.g. via peer RST or timer expiry). Never holds the guardrail lock across TCP shard locks.
    fn prune_closed_guardrail_flows(&self) {
        let handles = {
            let g = self.guardrail.lock().unwrap();
            if g.flow_count() == 0 {
                return;
            }
            g.flow_handles()
        };
        let dead: Vec<ConnHandle> = handles
            .into_iter()
            .filter(|&h| {
                matches!(
                    self.tcp.state(TcpSocketId::Conn(h)),
                    None | Some(TcpState::Closed)
                )
            })
            .collect();
        if !dead.is_empty() {
            let mut g = self.guardrail.lock().unwrap();
            for h in dead {
                g.remove_flow(h);
            }
        }
    }

    pub fn tcp_send(
        &self,
        sock: TcpSocketId,
        data: &[u8],
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        let mut all_actions = DeferredActions::new();
        let mut data_offset = 0usize;

        // Check in-stack egress domain guardrail for connected non-loopback flows.
        // Bytes are buffered inside the guardrail while `Pending` so zero pre-verdict
        // bytes hit the wire, and flushed in order once `Allowed`.
        if let Some(h) = self.tcp.resolve_conn(sock) {
            let is_connected = matches!(
                self.tcp.state(sock),
                Some(TcpState::Established | TcpState::CloseWait)
            );
            let is_loopback = self
                .tcp
                .tuple_row(sock)
                .map(|t| t.remote_addr().is_loopback())
                .unwrap_or(false);
            if is_connected && !is_loopback {
                let stage = self.guardrail.lock().unwrap().stage_outbound(h, data);
                match stage {
                    GuardrailStage::PassThrough => {}
                    GuardrailStage::BufferedPending(n) => {
                        return Ok((n, all_actions));
                    }
                    GuardrailStage::Denied(_) => {
                        let _ = self.with_tx(now_us, |tx| self.tcp.close(sock, now_us, tx));
                        return Err(Errno::EACCES);
                    }
                    GuardrailStage::AllowedWithBuffered { staged_from_chunk } => {
                        let fully_flushed =
                            self.flush_guardrail_pending(sock, h, now_us, &mut all_actions)?;
                        if !fully_flushed || staged_from_chunk >= data.len() {
                            return Ok((staged_from_chunk, all_actions));
                        }
                        data_offset = staged_from_chunk;
                    }
                    GuardrailStage::FlushPendingBeforeSend => {
                        let fully_flushed =
                            self.flush_guardrail_pending(sock, h, now_us, &mut all_actions)?;
                        if !fully_flushed {
                            if data.is_empty() {
                                return Ok((0, all_actions));
                            }
                            return Err(Errno::EAGAIN);
                        }
                    }
                }
            }
        }

        let mut total = data_offset;
        loop {
            let (res, actions) =
                self.with_tx(now_us, |tx| self.tcp.send(sock, &data[total..], now_us, tx));
            all_actions.extend(actions);
            match res {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    if total >= data.len() {
                        break;
                    }
                }
                Err(_) if total > 0 => break,
                Err(e) => return Err(e),
            }
        }
        Ok((total, all_actions))
    }

    pub fn tcp_recv(
        &self,
        sock: TcpSocketId,
        dst: &mut [u8],
        peek: bool,
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        let (n, actions) = self.with_tx(now_us, |tx| self.tcp.recv(sock, dst, peek, now_us, tx));
        Ok((n?, actions))
    }

    pub fn tcp_shutdown(
        &self,
        sock: TcpSocketId,
        shut_rd: bool,
        shut_wr: bool,
        now_us: u64,
    ) -> Result<DeferredActions, Errno> {
        let mut flush_actions = DeferredActions::new();
        if shut_wr && let Some(h) = self.tcp.resolve_conn(sock) {
            let _ = self.flush_guardrail_pending(sock, h, now_us, &mut flush_actions);
        }
        let (r, tx_actions) = self.with_tx(now_us, |tx| {
            self.tcp.shutdown(sock, shut_rd, shut_wr, now_us, tx)
        });
        let mut actions = r?;
        actions.extend(flush_actions);
        actions.extend(tx_actions);
        Ok(actions)
    }

    pub fn tcp_close(&self, sock: TcpSocketId, now_us: u64) -> Result<DeferredActions, Errno> {
        let mut flush_actions = DeferredActions::new();
        if let Some(h) = self.tcp.resolve_conn(sock) {
            let _ = self.flush_guardrail_pending(sock, h, now_us, &mut flush_actions);
            self.guardrail.lock().unwrap().remove_flow(h);
        }
        let (r, tx_actions) = self.with_tx(now_us, |tx| self.tcp.close(sock, now_us, tx));
        let mut actions = r?;
        actions.extend(flush_actions);
        actions.extend(tx_actions);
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
        let (r, mut actions) = self.with_tx(now_us, |tx| {
            self.tcp.setsockopt(sock, level, optname, val, now_us, tx)
        });
        r?;
        // Increasing `SO_SNDBUF` can immediately create TX buffer space and must wake
        // any thread blocked in `send`/`write`/`poll(POLLOUT)`.
        if level == crate::abi::SOL_SOCKET && optname == 7
        /* SO_SNDBUF */
        {
            if let Some(h) = self.tcp.resolve_conn(sock) {
                let _ = self.flush_guardrail_pending(sock, h, now_us, &mut actions);
                actions.push_wake(sock.wait_token(), Readiness::OUT);
                actions.push_wake(TcpSocketId::Conn(h).wait_token(), Readiness::OUT);
            } else {
                actions.push_wake(sock.wait_token(), Readiness::OUT);
            }
        }
        Ok(actions)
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

    pub fn tcp_inq_enabled(&self, sock: TcpSocketId) -> bool {
        self.tcp.tcp_inq_enabled(sock)
    }

    pub fn tcp_timestamp_enabled(&self, sock: TcpSocketId) -> bool {
        self.tcp.tcp_timestamp_enabled(sock)
    }

    // ========================================================================
    // UDP & ICMP Socket API
    // ========================================================================

    pub fn udp_socket(&self, domain: u16) -> Result<UdpSocketId, Errno> {
        self.udp.lock().unwrap().socket(domain)
    }

    pub fn udp_set_inode(&self, id: UdpSocketId, inode: u64) {
        self.udp.lock().unwrap().set_inode(id, inode);
    }

    pub fn udp_bind(&self, id: UdpSocketId, addr: SocketAddr) -> Result<SocketAddr, Errno> {
        self.udp.lock().unwrap().bind(id, addr)
    }

    pub fn udp_connect(&self, id: UdpSocketId, peer: SocketAddr) -> Result<(), Errno> {
        self.require_udp_route(id, peer.ip)?;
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
        self.udp_sendto_with_overrides(id, payload, dest, UdpSendOverrides::default(), now_us)
    }

    pub fn udp_sendto_with_overrides(
        &self,
        id: UdpSocketId,
        payload: &[u8],
        dest: Option<SocketAddr>,
        overrides: UdpSendOverrides,
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        if let Some(dest) = dest {
            self.require_udp_route(id, dest.ip)?;
        }
        let (v4, v6) = self.default_local_addrs();
        let (n, actions) = self.with_tx(now_us, |tx| {
            self.udp
                .lock()
                .unwrap()
                .sendto_with_overrides(id, payload, dest, overrides, v4, v6, tx)
        });
        Ok((n?, actions))
    }

    pub fn udp_recvfrom(
        &self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, SocketAddr, MsgFlags), Errno> {
        self.udp.lock().unwrap().recvfrom(id, dst, flags)
    }

    pub fn udp_recvfrom_with_meta(
        &self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, SocketAddr, MsgFlags, UdpRecvMeta), Errno> {
        self.udp.lock().unwrap().recvfrom_with_meta(id, dst, flags)
    }

    pub fn udp_recv_errqueue(
        &self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, UdpQueuedError, MsgFlags), Errno> {
        self.udp.lock().unwrap().recv_errqueue(id, dst, flags)
    }

    pub fn udp_last_rx_timestamp_us(&self, id: UdpSocketId) -> Result<Option<u64>, Errno> {
        self.udp.lock().unwrap().last_rx_timestamp_us(id)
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
        // Validate that `local_ip` is unspecified or a unicast address configured on a local interface.
        if !local_ip.is_unspecified() {
            if local_ip.version == 6 && local_ip.bytes[0] == 0xff {
                return Err(Errno::EINVAL);
            }
            let target_ip: std::net::IpAddr = if local_ip.version == 4 {
                std::net::IpAddr::V4(Ipv4Addr::from(local_ip.v4_octets()))
            } else {
                std::net::IpAddr::V6(std::net::Ipv6Addr::from(local_ip.bytes))
            };
            let ifaces = self.iface.read().unwrap();
            let has_addr = ifaces
                .iter_addrs(0)
                .into_iter()
                .any(|(_, a)| a.addr == target_ip);
            if !has_addr {
                return Err(net_errno::EADDRNOTAVAIL);
            }
        }
        self.icmp.lock().unwrap().bind(id, local_ip, echo_id)
    }

    pub fn icmp_connect(&self, id: IcmpSocketId, peer_ip: IpAddrBytes) -> Result<(), Errno> {
        self.icmp.lock().unwrap().connect(id, peer_ip)
    }

    pub fn icmp_getpeername(&self, id: IcmpSocketId) -> Result<SocketAddr, Errno> {
        self.icmp.lock().unwrap().getpeername(id)
    }

    pub fn icmp_getsockopt(
        &self,
        id: IcmpSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
    ) -> Result<usize, Errno> {
        self.icmp
            .lock()
            .unwrap()
            .getsockopt(id, level, optname, out)
    }

    pub fn icmp_setsockopt(
        &self,
        id: IcmpSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
    ) -> Result<(), Errno> {
        self.icmp
            .lock()
            .unwrap()
            .setsockopt(id, level, optname, val)
    }

    pub fn icmp_socket_options(
        &self,
        id: IcmpSocketId,
    ) -> Result<crate::sockopt::SocketOptions, Errno> {
        self.icmp.lock().unwrap().socket_options(id)
    }

    pub fn icmp_send_echo(
        &self,
        id: IcmpSocketId,
        dst_ip: IpAddrBytes,
        echo_seq: u16,
        payload: &[u8],
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        self.icmp_send_echo_opt(id, Some(dst_ip), echo_seq, payload, now_us)
    }

    pub fn icmp_send_echo_opt(
        &self,
        id: IcmpSocketId,
        dst_ip: Option<IpAddrBytes>,
        echo_seq: u16,
        payload: &[u8],
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        let (v4, v6) = self.default_local_addrs();
        let (n, actions) = self.with_tx(now_us, |tx| {
            self.icmp
                .lock()
                .unwrap()
                .send_echo_opt(id, dst_ip, echo_seq, payload, v4, v6, tx)
        });
        Ok((n?, actions))
    }

    pub fn icmp_recv_echo(&self, id: IcmpSocketId) -> Result<IcmpRxMessage, Errno> {
        self.icmp.lock().unwrap().recv_echo(id)
    }

    pub fn icmp_recv_echo_peek(
        &self,
        id: IcmpSocketId,
        peek: bool,
    ) -> Result<IcmpRxMessage, Errno> {
        self.icmp.lock().unwrap().recv_echo_peek(id, peek)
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

    /// Bound `tx_queue` at `frames` (default [`TX_QUEUE_MAX_FRAMES`]); frames past it are dropped
    /// at the tail and counted in `eth0`'s `tx_drop`.
    pub fn set_tx_queue_limit(&self, frames: usize) {
        self.tx_queue_limit.store(frames, Ordering::Relaxed);
    }

    /// Remove `eth0`'s routes, for a sandbox with no NIC behind `eth0`: off-box destinations
    /// then fail with `ENETUNREACH`, as on Linux with no route, instead of queueing frames.
    pub fn remove_eth0_routes(&self) {
        self.iface
            .write()
            .unwrap()
            .remove_routes_via(ETH0_IFINDEX, RT_TABLE_MAIN);
    }

    /// `ENETUNREACH` for a destination that is neither local nor covered by a route.
    fn require_route(&self, dst: IpAddrBytes) -> Result<(), Errno> {
        let ip = dst.to_v4_mapped().map_or_else(|| dst.to_ip(), IpAddr::V4);
        if ip.is_loopback()
            || ip.is_unspecified()
            || self.iface.read().unwrap().lookup_route(ip).is_some()
        {
            Ok(())
        } else {
            Err(net_errno::ENETUNREACH)
        }
    }

    /// UDP-specific route check: in addition to `require_route`, allows IPv4 multicast
    /// when the socket has `IP_MULTICAST_IF` configured, and allows IPv4 limited broadcast
    /// (`255.255.255.255`) when loopback is present (checked for `SO_BROADCAST` in `udp::sendto`).
    fn require_udp_route(&self, id: UdpSocketId, dst: IpAddrBytes) -> Result<(), Errno> {
        if dst.version == 0 {
            return Ok(());
        }
        let ip = dst.to_v4_mapped().map_or_else(|| dst.to_ip(), IpAddr::V4);
        if let IpAddr::V4(v4) = ip {
            if v4 == Ipv4Addr::BROADCAST {
                return Ok(());
            }
            if v4.is_multicast() && self.udp.lock().unwrap().has_multicast_send_if(id) {
                return Ok(());
            }
        } else if let IpAddr::V6(v6) = ip
            && v6.is_multicast()
            && self.udp.lock().unwrap().has_multicast_send_if_v6(id)
        {
            return Ok(());
        }
        self.require_route(dst)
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
        let batch_mode = frames.len() > 1;
        let (mut actions, tx_actions) = self.with_tx(now_us, |tx| {
            let mut actions = DeferredActions::new();
            for &(meta, raw) in frames {
                self.process_single_rx(meta, raw, false, now_us, tx, &mut actions, batch_mode);
            }
            // Flush any coalesced batch ACKs before finishing batch!
            if batch_mode {
                self.tcp.flush_all_pending_tx(now_us, tx);
            }
            actions
        });

        // Flush any guardrail-buffered outbound prefixes that previously hit TCP EAGAIN
        // now that peer ACKs / window updates may have freed SO_SNDBUF.
        actions.extend(self.flush_all_guardrail_pending(now_us));

        // Advance rx_consumer_idx cleanly at batch boundary.
        self.rx_consumer_idx
            .fetch_add(frames.len() as u64, Ordering::Release);

        actions.extend(tx_actions);
        (frames.len(), actions)
    }

    /// Drain all queued outbound external TX frames into `sink` without holding `tx_queue` across
    /// sink I/O (ring pushes / `eventfd` wakeups). Unsent frames on sink backpressure are prepended
    /// back to the front of `tx_queue` in FIFO order.
    ///
    /// # Concurrency
    /// Callers must serialize concurrent invocations of `drain_tx_batch` (single-drainer
    /// contract, satisfied by `WardenShmNicPump`'s `shared.tx` lock) to preserve strict FIFO
    /// frame ordering.
    pub fn drain_tx_batch(
        &self,
        sink: &mut impl TxFrameSink,
        now_us: u64,
    ) -> (usize, DeferredActions) {
        let (_, actions) = self.with_tx(now_us, |tx| self.tcp.flush_all_pending_tx(now_us, tx));

        let mut local = {
            let mut q = self.tx_queue.lock().unwrap();
            if q.is_empty() {
                return (0, actions);
            }
            core::mem::take(&mut *q)
        };

        let mut drained = 0usize;
        while let Some(frame) = local.pop_front() {
            let ok = sink.emit_in_place(frame.meta, frame.bytes.len(), |dst| {
                dst.copy_from_slice(&frame.bytes);
            });
            if !ok {
                local.push_front(frame);
                let mut q = self.tx_queue.lock().unwrap();
                while let Some(unsent) = local.pop_back() {
                    q.push_front(unsent);
                }
                break;
            }
            drained += 1;
        }
        (drained, actions)
    }

    /// Move all queued outbound external TX frames into `out` without copying payloads or
    /// holding `tx_queue` during subsequent NIC ring emission (`O(1)` swap when `out` is empty).
    pub fn drain_tx_frames(
        &self,
        out: &mut VecDeque<CapturedFrame>,
        now_us: u64,
    ) -> (usize, DeferredActions) {
        let (_, actions) = self.with_tx(now_us, |tx| self.tcp.flush_all_pending_tx(now_us, tx));
        let mut q = self.tx_queue.lock().unwrap();
        let n = q.len();
        if out.is_empty() {
            core::mem::swap(out, &mut *q);
        } else {
            out.append(&mut *q);
        }
        (n, actions)
    }

    /// Advance all TCP/reassembly timers at `now_us` and drain any pending loopback frames.
    pub fn poll_timers(&self, now_us: u64) -> DeferredActions {
        self.reasm.lock().unwrap().expire(now_us);
        let (mut actions, tx_actions) = self.with_tx(now_us, |tx| {
            let mut actions = DeferredActions::new();
            self.tcp.poll_all_timers(now_us, tx, &mut actions);
            actions
        });
        self.prune_closed_guardrail_flows();
        actions.extend(self.flush_all_guardrail_pending(now_us));
        actions.extend(tx_actions);
        if self.has_pending_loopback() {
            actions.extend(self.drain_loopback(now_us));
        }
        actions
    }

    pub fn next_timer_deadline_us(&self) -> Option<u64> {
        let tcp = self.tcp.next_timer_deadline_us();
        let reasm = self.reasm.lock().unwrap().next_expiry_us();
        match (tcp, reasm) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Reset the earliest-armed-timer watermark before scanning shards to park.
    #[inline]
    pub fn reset_timer_armed(&self) {
        self.tcp
            .timer_armed()
            .store(u64::MAX, std::sync::atomic::Ordering::SeqCst);
    }

    /// Earliest timer deadline armed since [`Self::reset_timer_armed`], or `u64::MAX` if none.
    #[inline]
    pub fn earliest_timer_armed(&self) -> u64 {
        self.tcp
            .timer_armed()
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Returns `true` if any loopback shard currently holds undrained frames.
    pub fn has_pending_loopback(&self) -> bool {
        self.lo_shards
            .iter()
            .any(|s| !s.0.queue.lock().unwrap().is_empty())
    }

    /// Total number of queued, undrained loopback frames across all loopback shards.
    pub fn pending_loopback_len(&self) -> usize {
        self.lo_shards
            .iter()
            .map(|s| s.0.queue.lock().unwrap().len())
            .sum()
    }

    /// Enqueue a frame directly onto its per-flow loopback shard without draining yet.
    ///
    /// Used by tests and handover harnesses to stage in-flight loopback frames prior to
    /// snapshotting or concurrent drain verification.
    pub fn enqueue_loopback_frame(&self, frame: CapturedFrame) {
        let lo_shard = self.loopback_shard_for_frame(&frame.bytes);
        {
            let mut st = self.stats_lo.lock().unwrap();
            st.tx_packets += 1;
            st.tx_bytes += frame.bytes.len() as u64;
        }
        self.lo_shards[lo_shard]
            .0
            .queue
            .lock()
            .unwrap()
            .push_back(frame);
    }

    /// Drain all queued loopback frames across every loopback shard at `now_us`.
    pub fn drain_loopback(&self, now_us: u64) -> DeferredActions {
        let mut actions = DeferredActions::new();
        let all_mask = if self.lo_shards.len() == 64 {
            u64::MAX
        } else {
            (1u64 << self.lo_shards.len()) - 1
        };
        self.deliver_loopback(all_mask, now_us, &mut actions);
        actions
    }

    /// Run `emit` with a sink that routes every frame as it is produced, then deliver any
    /// loopback frames it queued.
    fn with_tx<R>(
        &self,
        now_us: u64,
        emit: impl FnOnce(&mut StackTx<'_>) -> R,
    ) -> (R, DeferredActions) {
        let mut tx = StackTx {
            stack: self,
            now_us,
            looped_shards: 0,
        };
        let r = emit(&mut tx);
        let mut actions = DeferredActions::new();
        if tx.looped_shards != 0 {
            self.deliver_loopback(tx.looped_shards, now_us, &mut actions);
        }
        (r, actions)
    }

    /// Compute the symmetric per-flow loopback shard index for a raw IPv4/IPv6 frame.
    ///
    /// Both directions of a TCP or UDP loopback flow hash to the same shard, so a single
    /// per-shard `drain_lock` serializes the entire flow without cross-shard ping-pong.
    #[inline]
    fn loopback_shard_for_frame(&self, frame: &[u8]) -> usize {
        if self.lo_shard_mask == 0 || frame.len() < 20 {
            return 0;
        }
        match frame[0] >> 4 {
            4 => {
                let ihl = ((frame[0] & 0x0f) as usize) * 4;
                let proto = frame[9];
                let frag_off = u16::from_be_bytes([frame[6], frame[7]]) & 0x1fff;
                if (proto == IP_PROTO_TCP || proto == IP_PROTO_UDP)
                    && frag_off == 0
                    && ihl >= 20
                    && frame.len() >= ihl + 4
                {
                    let src = IpAddrBytes::v4(frame[12], frame[13], frame[14], frame[15]);
                    let dst = IpAddrBytes::v4(frame[16], frame[17], frame[18], frame[19]);
                    let sp = u16::from_be_bytes([frame[ihl], frame[ihl + 1]]);
                    let dp = u16::from_be_bytes([frame[ihl + 2], frame[ihl + 3]]);
                    (flow_hash_from_tuple(&src, &dst, sp, dp) as usize) & self.lo_shard_mask
                } else {
                    0
                }
            }
            6 if frame.len() >= 44 => {
                let next_hdr = frame[6];
                if next_hdr == IP_PROTO_TCP || next_hdr == IP_PROTO_UDP {
                    let mut src_b = [0u8; 16];
                    let mut dst_b = [0u8; 16];
                    src_b.copy_from_slice(&frame[8..24]);
                    dst_b.copy_from_slice(&frame[24..40]);
                    let src = IpAddrBytes::v6(src_b);
                    let dst = IpAddrBytes::v6(dst_b);
                    let sp = u16::from_be_bytes([frame[40], frame[41]]);
                    let dp = u16::from_be_bytes([frame[42], frame[43]]);
                    (flow_hash_from_tuple(&src, &dst, sp, dp) as usize) & self.lo_shard_mask
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    /// Route one emitted frame: loopback destinations go to their flow's `lo_shards` queue
    /// (returning `Some(lo_shard_idx)`); external frames pass through egress port-block NAT
    /// (when configured) onto `tx_queue` (returning `None`).
    fn route_frame(&self, mut frame: CapturedFrame, now_us: u64) -> Option<usize> {
        let suppress_v6_mcast_loop = frame.meta.has_flag(NIC_FLAG_EGRESS)
            && frame.bytes.len() >= 40
            && (frame.bytes[0] >> 4) == 6
            && frame.bytes[24] == 0xff;
        if !suppress_v6_mcast_loop && self.is_frame_dst_local(&frame.bytes) {
            let lo_shard = self.loopback_shard_for_frame(&frame.bytes);
            {
                let mut st = self.stats_lo.lock().unwrap();
                st.tx_packets += 1;
                st.tx_bytes += frame.bytes.len() as u64;
            }
            self.lo_shards[lo_shard]
                .0
                .queue
                .lock()
                .unwrap()
                .push_back(frame);
            return Some(lo_shard);
        }
        // Egress port-block NAT is skipped on dedicated ingress / IPv6.
        let keep = {
            let mut nat = self.nat.lock().unwrap();
            nat.blocks().is_empty()
                || matches!(
                    nat.translate_outbound(&mut frame.bytes, &mut frame.meta, now_us),
                    NatOutcome::Translated { .. } | NatOutcome::Bypassed
                )
        };
        let mut q = self.tx_queue.lock().unwrap();
        let mut st = self.stats_eth0.lock().unwrap();
        if keep && q.len() < self.tx_queue_limit.load(Ordering::Relaxed) {
            st.tx_packets += 1;
            st.tx_bytes += frame.bytes.len() as u64;
            q.push_back(frame);
        } else {
            st.tx_drop += 1;
        }
        None
    }

    /// Deliver queued loopback frames into RX for every shard bit in `initial_mask` until
    /// empty. Holding each shard's `drain_lock` across `pop_front` + `process_single_rx`
    /// prevents two concurrent drainers from reordering frames of the same flow, while
    /// distinct flows on different shards drain in parallel.
    fn deliver_loopback(&self, initial_mask: u64, now_us: u64, actions: &mut DeferredActions) {
        let mut pending_mask = initial_mask;
        let mut budget = 1usize << 16;
        while pending_mask != 0 && budget > 0 {
            let shard_idx = pending_mask.trailing_zeros() as usize;
            let shard_bit = 1u64 << shard_idx;
            pending_mask &= !shard_bit;
            if shard_idx >= self.lo_shards.len() {
                continue;
            }
            let lo = &self.lo_shards[shard_idx].0;
            let _drain_guard = lo.drain_lock.lock().unwrap();
            while budget > 0 {
                let next = lo.queue.lock().unwrap().pop_front();
                let Some(lo_frame) = next else {
                    break;
                };
                budget -= 1;
                let mut tx = StackTx {
                    stack: self,
                    now_us,
                    looped_shards: 0,
                };
                self.process_single_rx(
                    lo_frame.meta,
                    &lo_frame.bytes,
                    true,
                    now_us,
                    &mut tx,
                    actions,
                    false,
                );
                // Any reply hashed to `shard_idx` is drained by this same inner loop;
                // replies hashed to another shard are scheduled after releasing `drain_lock`.
                pending_mask |= tx.looped_shards & !shard_bit;
            }
        }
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
        if let IpAddr::V4(v4) = dst_ip
            && (v4.is_multicast() || v4 == Ipv4Addr::BROADCAST)
        {
            return true;
        }
        if let IpAddr::V6(v6) = dst_ip
            && v6.is_multicast()
        {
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
        tx_sink: &mut impl TxFrameSink,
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
        let (ip_pkt, full_frame) =
            if ip.version == 4 && (ip.more_fragments || ip.frag_offset_bytes > 0) {
                let mut reasm = self.reasm.lock().unwrap();
                let Some(complete) = reasm.insert(frame_slice, &ip, now_us) else {
                    if let Some(d) = reasm.next_expiry_us() {
                        let armed = self.tcp.timer_armed();
                        if d < armed.load(std::sync::atomic::Ordering::SeqCst) {
                            armed.fetch_min(d, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    return;
                };
                drop(reasm);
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
                if (seg.flags & TCP_RST) != 0 {
                    self.prune_closed_guardrail_flows();
                }
            }
            IP_PROTO_UDP => {
                let Some(dgram) = parse_udp_from_ip(&ip_pkt, csum_mode) else {
                    return;
                };
                let res = self
                    .udp
                    .lock()
                    .unwrap()
                    .on_udp_datagram_at(&dgram, now_us, actions);
                if res == UdpDeliverOutcome::PortUnreachable
                    && !dgram.dst_ip.is_non_unicast()
                    && !dgram.src_ip.is_non_unicast()
                {
                    // Quote up to 548 bytes for ICMPv4 (RFC 1812) and 1232 bytes for ICMPv6
                    // (RFC 4443) so `IP_RECVERR` / `IPV6_RECVERR` delivers the original payload.
                    let (icmp_type, icmp_code, max_quote) = if dgram.dst_ip.version == 4 {
                        (
                            ICMPV4_DEST_UNREACH,
                            ICMPV4_CODE_PORT_UNREACH,
                            548usize.min(full_frame.len()),
                        )
                    } else {
                        (
                            ICMPV6_DEST_UNREACH,
                            ICMPV6_CODE_PORT_UNREACH,
                            1232usize.min(full_frame.len()),
                        )
                    };
                    let quote = &full_frame[..max_quote];
                    let total = icmp_packet_len(dgram.dst_ip.version, quote.len());
                    let mut nic_flags = 0u16;
                    if self.config.checksum == ChecksumMode::Offloaded {
                        nic_flags |= NIC_FLAG_TX_CSUM;
                    }
                    if !from_loopback {
                        nic_flags |= NIC_FLAG_EGRESS;
                    }
                    let fm = NicFrameMeta::new(nic_flags, 0, total as u32);
                    let csum = self.config.checksum;
                    tx_sink.emit_in_place(fm, total, |b| {
                        write_ip_icmp_into(
                            b,
                            &dgram.dst_ip,
                            &dgram.src_ip,
                            icmp_type,
                            icmp_code,
                            [0; 4],
                            0,
                            64,
                            quote,
                            csum,
                        );
                    });
                }
            }
            IP_PROTO_ICMP | IP_PROTO_ICMPV6 => {
                let Some(pkt) = parse_icmp_from_ip(&ip_pkt, csum_mode) else {
                    return;
                };
                let (ip_tos, ip_ttl) = if ip_pkt.version == 4 && full_frame.len() >= 20 {
                    (full_frame[1], full_frame[8])
                } else if ip_pkt.version == 6 && full_frame.len() >= 40 {
                    (
                        ((full_frame[0] & 0x0f) << 4) | (full_frame[1] >> 4),
                        full_frame[7],
                    )
                } else {
                    (0, 64)
                };
                let ifindex = if pkt.dst_ip.is_loopback() {
                    LO_IFINDEX
                } else {
                    let target_ip =
                        pkt.dst_ip
                            .to_v4()
                            .map(std::net::IpAddr::V4)
                            .unwrap_or_else(|| {
                                std::net::IpAddr::V6(std::net::Ipv6Addr::from(pkt.dst_ip.bytes))
                            });
                    self.iface
                        .read()
                        .unwrap()
                        .nl_addrs(0)
                        .into_iter()
                        .find(|(_, a)| a.addr == target_ip)
                        .map_or(ETH0_IFINDEX, |(idx, _)| idx)
                };
                let action = self
                    .icmp
                    .lock()
                    .unwrap()
                    .on_icmp_packet_with_meta(&pkt, ip_tos, ip_ttl, ifindex, tx_sink, actions);
                if let IcmpIngressAction::PropagateError { kind, quoted } = action {
                    self.propagate_icmp_error(&pkt, kind, quoted, now_us, tx_sink, actions);
                }
            }
            _ => {}
        }
    }

    fn propagate_icmp_error(
        &self,
        pkt: &ParsedIcmpPacket<'_>,
        kind: IcmpErrorKind,
        quoted: crate::wire::icmp::QuotedFlow,
        now_us: u64,
        tx_sink: &mut impl TxFrameSink,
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
                // Extract the quoted original UDP payload (after quoted IP header + 8-byte UDP hdr).
                let udp_payload_off = quoted.inner_ip_hdr_len + 8;
                let quoted_payload = if pkt.payload.len() > udp_payload_off {
                    &pkt.payload[udp_payload_off..]
                } else {
                    &[]
                };
                self.udp.lock().unwrap().on_icmp_error(
                    &quoted.inner_src_ip,
                    quoted.inner_src_port,
                    &quoted.inner_dst_ip,
                    quoted.inner_dst_port,
                    errno,
                    new_pmtu,
                    &pkt.src_ip,
                    pkt.icmp_type,
                    pkt.code,
                    quoted_payload,
                    actions,
                );
            }
            _ => {}
        }
    }

    // ========================================================================
    // T8 Snapshots, Restore, Clone Reset (Hazard B:F5.4) & M8 Schema Upgrades
    // ========================================================================

    /// Capture a transient snapshot (live move / blue-green upgrade) preserving CoW extent handles,
    /// exact parked `rx_consumer_idx`, queued loopback frames, and observed monotonic clock base.
    pub fn snapshot_transient(&self) -> NetStackSnapshot {
        self.capture_snapshot(SnapshotMode::Transient, None)
    }

    /// Capture a transient snapshot recording an explicit source monotonic clock `now_us`.
    pub fn snapshot_transient_at(&self, now_us: u64) -> NetStackSnapshot {
        self.capture_snapshot(SnapshotMode::Transient, Some(now_us))
    }

    /// Capture a durable snapshot marking transient TLS/secret metadata stripped.
    pub fn snapshot_durable(&self) -> NetStackSnapshot {
        self.capture_snapshot(SnapshotMode::Durable, None)
    }

    /// Capture a durable snapshot recording an explicit source monotonic clock `now_us`.
    pub fn snapshot_durable_at(&self, now_us: u64) -> NetStackSnapshot {
        self.capture_snapshot(SnapshotMode::Durable, Some(now_us))
    }

    fn capture_snapshot(&self, mode: SnapshotMode, now_us: Option<u64>) -> NetStackSnapshot {
        let tcp = match now_us {
            Some(t) => self.tcp.snapshot_full_at(t),
            None => self.tcp.snapshot_full(),
        };
        let clock_base_us = tcp.clock_base_us.or(now_us);
        let udp = self.udp.lock().unwrap().snapshot();
        let icmp = self.icmp.lock().unwrap().snapshot();
        let iface = self.iface.read().unwrap().snapshot();
        let nat = self.nat.lock().unwrap().snapshot();
        let guardrail_policy = self.guardrail.lock().unwrap().policy().clone();
        let sysctl = *self.sysctl.read().unwrap();
        let (schema_version, v3_activated) = self.tcp.schema_version();
        let mut lo_queue = Vec::new();
        for shard in &self.lo_shards {
            let q = shard.0.queue.lock().unwrap();
            lo_queue.extend(q.iter().cloned());
        }
        NetStackSnapshot {
            mode,
            transient_secrets_stripped: mode == SnapshotMode::Durable,
            schema_version,
            v3_activated,
            sandbox_epoch: self.sandbox_epoch(),
            rx_consumer_idx: self.rx_consumer_idx(),
            clock_base_us,
            iface,
            nat,
            guardrail_policy,
            sysctl,
            tcp,
            udp,
            icmp,
            lo_queue,
        }
    }

    /// Restore a [`NetStack`] from a transient or durable [`NetStackSnapshot`] (same-host clock).
    pub fn restore_snapshot(
        snap: &NetStackSnapshot,
        config: TcpConfig,
    ) -> Result<Self, SnapshotError> {
        Self::restore_snapshot_inner(snap, config, None)
    }

    /// Restore a [`NetStack`] from a [`NetStackSnapshot`] on a host whose monotonic clock is
    /// `dst_now_us` (microseconds), rebasing RFC 7323 TSval offsets, RACK/CUBIC timestamps,
    /// NAT activity timestamps, and all active TCP timer deadlines from `snap.clock_base_us`
    /// onto `dst_now_us`. Legacy snapshots without a recorded clock base restore without rebasing.
    pub fn restore_snapshot_at(
        snap: &NetStackSnapshot,
        config: TcpConfig,
        dst_now_us: u64,
    ) -> Result<Self, SnapshotError> {
        Self::restore_snapshot_inner(snap, config, Some(dst_now_us))
    }

    fn restore_snapshot_inner(
        snap: &NetStackSnapshot,
        config: TcpConfig,
        dst_now_us: Option<u64>,
    ) -> Result<Self, SnapshotError> {
        let iface = InterfaceTable::restore_resume(&snap.iface);
        let tcp = TcpEngine::restore_from_snapshot_at(&snap.tcp, config, dst_now_us)?;
        let udp = UdpTable::restore(&snap.udp, config.checksum)?;
        let icmp = IcmpEngine::restore(&snap.icmp, config.checksum)?;
        let mut nat = NatTable::restore(&snap.nat)?;
        if let (Some(src_now), Some(dst_now)) =
            (snap.clock_base_us.or(snap.tcp.clock_base_us), dst_now_us)
        {
            nat.rebase_clock(src_now, dst_now);
        }
        let (lo_shards, lo_shard_mask) = Self::build_lo_shards(tcp.num_shards());

        let stack = Self {
            iface: RwLock::new(iface),
            tcp,
            udp: Mutex::new(udp),
            icmp: Mutex::new(icmp),
            reasm: Mutex::new(Ipv4Reassembler::default()),
            nat: Mutex::new(nat),
            guardrail: Mutex::new(DomainGuardrail::new(snap.guardrail_policy.clone())),
            sysctl: RwLock::new(snap.sysctl),
            tx_queue: Mutex::new(VecDeque::new()),
            tx_queue_limit: AtomicUsize::new(TX_QUEUE_MAX_FRAMES),
            lo_shards,
            lo_shard_mask,
            stats_lo: Mutex::new(InterfaceCounters::default()),
            stats_eth0: Mutex::new(InterfaceCounters::default()),
            sandbox_epoch: AtomicU64::new(snap.sandbox_epoch.raw()),
            rx_consumer_idx: AtomicU64::new(snap.rx_consumer_idx),
            config,
        };

        for frame in &snap.lo_queue {
            let idx = stack.loopback_shard_for_frame(&frame.bytes);
            stack.lo_shards[idx]
                .0
                .queue
                .lock()
                .unwrap()
                .push_back(frame.clone());
        }

        Ok(stack)
    }

    /// Clone a restored sandbox (Hazard B:F5.4):
    /// 1. Renumbers `eth0` IPv6 & MAC via `InterfaceTable::renumber_for_clone(new_job_id)`.
    /// 2. Bumps `sandbox_epoch`.
    /// 3. Eagerly resets all inherited active/connecting/closing TCP connections with `ECONNRESET`
    ///    and emits `EPOLLERR | EPOLLHUP` wake events.
    /// 4. Keeps all **listening TCP sockets**, **UDP sockets**, and **ICMP sockets** intact!
    pub fn on_clone(&self, new_job_id: JobId) -> (usize, DeferredActions) {
        let new_epoch = {
            let mut tbl = self.iface.write().unwrap();
            tbl.renumber_for_clone(new_job_id);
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
