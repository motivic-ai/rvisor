//! Unified per-sandbox network stack (`NetStack`) integrating:
//! - `InterfaceTable` (`lo` + `eth0` addresses & routing table)
//! - Multi-core flow-hash-sharded [`TcpEngine`]
//! - Columnar [`UdpTable`] & [`IcmpEngine`]
//! - Bounded [`Ipv4Reassembler`]
//! - Per-sandbox egress port-block [`NatTable`] & in-stack [`DomainGuardrail`]
//! - Virtual NIC batch RX/TX with parked `rx_consumer_idx`
//! - T8 Transient/Durable snapshots, clone eager reset (Hazard B:F5.4), and M8 schema upgrades

mod dataplane;
pub mod harness;
pub mod snapshot;
mod sockets;

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{DeferredActions, MsgFlags, Readiness, SandboxEpoch, SnapshotError};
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
