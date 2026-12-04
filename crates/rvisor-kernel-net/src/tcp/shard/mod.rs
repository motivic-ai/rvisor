//! Single flow-hash-sharded columnar TCP table and full RFC 9293 + modern Linux
//! TCP state machine.
//!
//! Each [`TcpShard`] is self-contained with **zero cross-shard lock dependencies**:
//! - Fixed-width plain-data columns (`ColumnStore`) with per-4 KiB-page dirty bitmaps.
//! - Lazy 4 KiB CoW extent-backed RX/TX ring buffers + per-shard [`ExtentFreeList`].
//! - Zero-copy scatter-gather TX serialization directly into [`TxFrameSink`] (including
//!   up to 64 KiB GSO frames).
//! - Explicit deferred wake events (`DeferredActions`) returned to callers after unlocking.

mod handshake;
mod rx;
mod snapshot;
mod socket_ops;
mod timers;
mod tx;

use timers::user_timeout_deadline_us;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{DeferredActions, Readiness, SandboxEpoch, SnapshotError};
use crate::buf::{
    ColumnStore, DirtyColumnPages, ExtentFreeList, ExtentRingBuf, ExtentRingSnapshot,
};
use crate::sockopt::TcpInfo;
use crate::tcp::columns::{
    BufMetaRow, CaState, CongestionAlgo, ConnHandle, ConnTupleRow, EcnTelemetryV2Row,
    HOT_FLAG_APP_LIMITED, HOT_FLAG_FIN_QUEUED, HOT_FLAG_FIN_SENT, HOT_FLAG_IN_RECOVERY,
    HOT_FLAG_NEED_ACK, HOT_FLAG_SHUT_RD, HOT_FLAG_SHUT_WR, HOT_FLAG_USER_CLOSED, NetSchemaVersion,
    OPT_FLAG_CORK, OPT_FLAG_KEEPALIVE, OPT_FLAG_LINGER_ON, OPT_FLAG_NODELAY, OPT_FLAG_QUICKACK,
    OPT_FLAG_RCVBUF_LOCK, OPT_FLAG_REUSEADDR, OPT_FLAG_REUSEPORT, OPT_FLAG_SNDBUF_LOCK, RttNsV3Row,
    SackCubicRackRow, StatsRow, TUPLE_FLAG_ACCEPTED, TUPLE_FLAG_DEDICATED_INGRESS,
    TUPLE_FLAG_ECN_NEGOTIATED, TUPLE_FLAG_LOOPBACK, TUPLE_FLAG_PASSIVE_OPEN, TUPLE_FLAG_SACK_PERM,
    TUPLE_FLAG_SYN_COOKIE_BORN, TUPLE_FLAG_TS_ENABLED, TUPLE_FLAG_V6ONLY,
    TUPLE_FLAG_WSCALE_ENABLED, TcpHotRow, TcpOptsRow, TcpState, TimersRow,
    WARM_FLAG_ECN_CWR_NEEDED, WARM_FLAG_ECN_ECHO, WARM_FLAG_FAST_CONV, WARM_FLAG_PERSIST_ACTIVE,
    WARM_FLAG_REORDERED, WARM_FLAG_TLP_IN_FLIGHT, seq_ge, seq_gt, seq_le, seq_lt,
};
use crate::tcp::congestion::{self, HyStartState, INITIAL_CWND_SEGS, PriorCongestionState, Prr};
use crate::tcp::flow_map::{FlowKey, FlowMap};
use crate::tcp::rack::{self, PLPMTUD_BASE_MSS_V4, PLPMTUD_BASE_MSS_V6, SentSegTracker};
use crate::tcp::sack::{OooQueue, SackScoreboard};
use crate::wire::ip::{IPV4_HDR_LEN, IPV6_HDR_LEN, IpAddrBytes};
use crate::wire::nic::{
    ChecksumMode, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_GSO, NIC_FLAG_TX_CSUM,
    NIC_MAX_GSO_PAYLOAD_LEN, NicFrameMeta, TxFrameSink,
};
use crate::wire::tcp::{
    ParsedTcpSegment, TCP_ACK, TCP_CWR, TCP_ECE, TCP_FIN, TCP_MIN_HDR_LEN, TCP_PSH, TCP_RST,
    TCP_SYN, TcpOptions, TcpTxParams, tcp_packet_len, write_ip_tcp_from_extents, write_ip_tcp_into,
};

/// Linux `ETIMEDOUT` (`110`).
pub const ETIMEDOUT: Errno = Errno(110);
/// Linux `EPIPE` (`32`).
pub const EPIPE: Errno = Errno(32);

/// Default TCP timer constants (microseconds).
pub const DEFAULT_INITIAL_RTO_US: u32 = 1_000_000; // 1s (RFC 6298)
pub const DEFAULT_MIN_RTO_US: u32 = 200_000; // 200ms (Linux TCP_RTO_MIN)
pub const DEFAULT_MAX_RTO_US: u32 = 120_000_000; // 120s (Linux TCP_RTO_MAX)
pub const DEFAULT_DELACK_US: u64 = 40_000; // 40ms (Linux TCP_DELACK_MIN)
pub const DEFAULT_TIMEWAIT_US: u64 = 60_000_000; // 60s (Linux TCP_TIMEWAIT_LEN)
pub const DEFAULT_CORK_TIMEOUT_US: u64 = 200_000; // 200ms
pub const CHALLENGE_ACK_LIMIT_PER_SEC: u32 = 1000;
/// 24 days in milliseconds (RFC 7323 PAWS idle exemption threshold).
const PAWS_IDLE_EXEMPT_US: u64 = 24 * 86_400 * 1_000_000;
/// Linux `TCP_PAWS_WINDOW`: a TSval this many ticks behind `TS.Recent` still passes PAWS.
const PAWS_WINDOW: u32 = 1;

/// Per-shard TCP configuration parameters.
#[derive(Copy, Clone, Debug)]
pub struct TcpConfig {
    pub mtu: u32,
    pub checksum: ChecksumMode,
    pub gso_enabled: bool,
    pub default_rcvbuf: u32,
    pub default_sndbuf: u32,
    pub max_rcvbuf: u32,
    pub max_sndbuf: u32,
    pub enable_timestamps: bool,
    pub enable_sack: bool,
    pub enable_window_scaling: bool,
    pub enable_delayed_ack: bool,
    pub enable_rack: bool,
    pub enable_tlp: bool,
    pub enable_plpmtud: bool,
    pub enable_ecn: bool,
    pub enable_rcv_autotuning: bool,
    pub default_cc: CongestionAlgo,
    pub timewait_us: u64,
    pub min_rto_us: u32,
    pub max_rto_us: u32,
    pub timewait_reuse: bool,
    pub ignore_rst_in_timewait: bool,
    /// RFC 5961 §7 maximum challenge ACKs emitted per 1-second epoch per shard
    /// (Linux `net.ipv4.tcp_challenge_ack_limit`, default `1000`).
    pub challenge_ack_limit: u32,
    /// Minimum RTT-increase threshold (microseconds) for RFC 9406 HyStart++.
    /// `0` disables HyStart++ (classic RFC 5681 slow start).
    pub hystart_min_rtt_thresh_us: u32,
}

impl Default for TcpConfig {
    fn default() -> Self {
        Self {
            mtu: 1500,
            checksum: ChecksumMode::Software,
            gso_enabled: false,
            default_rcvbuf: 256 * 1024,
            default_sndbuf: 256 * 1024,
            max_rcvbuf: 4 * 1024 * 1024,
            max_sndbuf: 4 * 1024 * 1024,
            enable_timestamps: true,
            enable_sack: true,
            enable_window_scaling: true,
            enable_delayed_ack: true,
            enable_rack: true,
            enable_tlp: true,
            enable_plpmtud: true,
            enable_ecn: false,
            enable_rcv_autotuning: true,
            default_cc: CongestionAlgo::Cubic,
            timewait_us: DEFAULT_TIMEWAIT_US,
            min_rto_us: DEFAULT_MIN_RTO_US,
            max_rto_us: DEFAULT_MAX_RTO_US,
            timewait_reuse: true,
            ignore_rst_in_timewait: true,
            challenge_ack_limit: CHALLENGE_ACK_LIMIT_PER_SEC,
            hystart_min_rtt_thresh_us: 0,
        }
    }
}

impl TcpConfig {
    /// RFC 7323 receive shift for a SYN, sized (like Linux from `tcp_rmem[2]`) for the largest
    /// buffer `rcvbuf` can autotune to, since the shift cannot change after the handshake. A
    /// buffer the application sized with `SO_RCVBUF` does not autotune.
    pub fn rcv_wscale(&self, rcvbuf: u32, opt_flags: u16) -> u8 {
        if self.enable_rcv_autotuning && (opt_flags & OPT_FLAG_RCVBUF_LOCK) == 0 {
            TcpShard::calc_window_scale(rcvbuf.max(self.max_rcvbuf))
        } else {
            TcpShard::calc_window_scale(rcvbuf)
        }
    }
}

/// Outcome returned by [`TcpShard::on_segment`] when the packet interacts with a listener
/// (e.g., TIME_WAIT reuse or completed passive handshake).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SegmentOutcome {
    Handled,
    NoMatchingFlow,
    /// Existing TIME_WAIT connection was torn down so a new SYN can be accepted by the listener.
    TimeWaitReused,
    /// Passive child completed 3-way handshake and is ready to enter its listener's accept queue.
    PassiveEstablished {
        listener_id: u32,
        child: ConnHandle,
    },
}

/// Loss-recovery counters of a shard, bumped only where recovery state changes.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RecoveryStats {
    /// Fast recoveries entered (SACK, RACK, three duplicate ACKs).
    pub fast_recoveries: u64,
    /// Retransmission timeouts that fired with data outstanding.
    pub rtos: u64,
    /// Recoveries undone as spurious (timestamps, D-SACK).
    pub undos: u64,
}

impl core::ops::AddAssign for RecoveryStats {
    fn add_assign(&mut self, o: Self) {
        self.fast_recoveries += o.fast_recoveries;
        self.rtos += o.rtos;
        self.undos += o.undos;
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LossEventKind {
    FastRecovery,
    Rto,
    Exit,
    Undo,
}

/// One recovery transition of a connection, kept while the shard's loss trace is on.
#[derive(Copy, Clone, Debug)]
pub struct LossEvent {
    pub at_us: u64,
    pub slot: u32,
    pub kind: LossEventKind,
    /// After the transition, in bytes.
    pub cwnd: u32,
    pub ssthresh: u32,
    /// `snd_nxt - snd_una` and the SACKed bytes in it.
    pub flight: u32,
    pub sacked: u32,
    /// Retransmissions of the connection so far.
    pub retransmits: u32,
}

/// Auxiliary non-columnar per-connection state (queues & trackers; kept empty on idle sockets).
#[derive(Clone, Debug, Default)]
struct AuxConnState {
    ooo: OooQueue,
    scoreboard: SackScoreboard,
    sent: SentSegTracker,
    prior_cc: PriorCongestionState,
    high_rxt: u32,
    recovery_tsval: u32,
    /// Latest clock a TSval was made from. Callers on different threads can arrive at the
    /// shard lock with clocks read out of order; RFC 7323 needs TSval never to go backwards.
    tsval_clock_us: u64,
    last_ts_update_us: u64,
    deferred_accept_waiting: bool,
    cork_since_us: u64,
    ipv4_id_seq: u16,
    retransmits_total: u32,
    last_data_sent_us: u64,
    last_ack_sent_us: u64,
    last_data_recv_us: u64,
    last_ack_recv_us: u64,
    plpmtu_probe_end_seq: Option<u32>,
    plpmtu_ceiling_mss: u16,
    /// RFC 8985 reorder timer: when the segments RACK is still waiting on are due.
    rack_reo_deadline_us: u64,
    prr: Prr,
    /// Retransmissions of this recovery episode not yet shown spurious by a D-SACK.
    undo_retrans: u32,
    /// Delivery-rate BDP estimator for send-buffer autotuning: counts bytes ACKed per RTT.
    bdp_window_start_us: u64,
    bdp_window_bytes: u32,
    est_bdp: u32,
    /// RFC 9406 HyStart++ state (allocated only while in slow start when enabled).
    hystart: Option<Box<HyStartState>>,
    /// VFS socket inode (`FileDescription` handle) exposed in `/proc/net/tcp{,6}` (`0` = unset).
    inode: u64,
}

/// Snapshot of out-of-order receive segments for a single slot `(seq, payload, has_fin)`.
pub type OooSlotSnapshot = (u32, Vec<(u32, Vec<u8>, bool)>);

/// Snapshot output produced by one [`TcpShard`] during a stop-the-world pause.
#[derive(Clone, Debug, Default)]
pub struct ShardSnapshot {
    pub shard_id: u16,
    pub schema_version: NetSchemaVersion,
    pub v3_activated: bool,
    /// Monotonic clock value in microseconds on the source host when this shard snapshot was
    /// captured (`None` for legacy snapshots without a recorded clock base).
    pub clock_base_us: Option<u64>,
    pub live_connections: usize,
    pub next_slot: u32,
    pub isn_counter: u32,
    pub dirty_pages_total: usize,
    pub dirty_bytes_copied: usize,
    pub headers: DirtyColumnPages,
    pub tuples: DirtyColumnPages,
    pub hot: DirtyColumnPages,
    pub sack_cubic_rack: DirtyColumnPages,
    pub buf_meta: DirtyColumnPages,
    pub timers: DirtyColumnPages,
    pub opts: DirtyColumnPages,
    pub stats: DirtyColumnPages,
    pub ecn_v2: Option<DirtyColumnPages>,
    pub rtt_ns_v3: Option<DirtyColumnPages>,
    pub extent_refs_snapshotted: usize,
    pub rx_snapshots: Vec<(u32, ExtentRingSnapshot)>,
    pub tx_snapshots: Vec<(u32, ExtentRingSnapshot)>,
    pub ooo_snapshots: Vec<OooSlotSnapshot>,
}

/// Summary row for `/proc/net/tcp` and `/proc/net/tcp6` formatting.
#[derive(Copy, Clone, Debug)]
pub struct TcpProcEntry {
    pub handle: ConnHandle,
    pub inode: u64,
    pub ip_version: u8,
    pub local_ip: IpAddrBytes,
    pub local_port: u16,
    pub remote_ip: IpAddrBytes,
    pub remote_port: u16,
    pub state: TcpState,
    pub tx_queue: u32,
    pub rx_queue: u32,
    pub retransmits: u8,
    pub rto_us: u32,
}

/// Independent flow-hash shard holding columnar connection tables and extent buffers.
pub struct TcpShard {
    pub shard_id: u16,
    pub config: TcpConfig,
    pub schema_version: NetSchemaVersion,
    pub v3_activated: bool,

    // Fixed-width plain-data 4 KiB-page-aligned columns:
    pub headers: ColumnStore<4>,
    pub tuples: ColumnStore<{ ConnTupleRow::SIZE }>,
    pub hot: ColumnStore<{ TcpHotRow::SIZE }>,
    pub sack_cubic_rack: ColumnStore<{ SackCubicRackRow::SIZE }>,
    pub buf_meta: ColumnStore<{ BufMetaRow::SIZE }>,
    pub timers: ColumnStore<{ TimersRow::SIZE }>,
    pub opts: ColumnStore<{ TcpOptsRow::SIZE }>,
    pub stats: ColumnStore<{ StatsRow::SIZE }>,

    // M8 chained schema upgrade columns:
    pub ecn_v2: Option<ColumnStore<{ EcnTelemetryV2Row::SIZE }>>,
    pub rtt_ns_v3: Option<ColumnStore<{ RttNsV3Row::SIZE }>>,

    // Extent-backed socket buffers + per-shard L1/L2-hot extent free-list:
    rx_bufs: Vec<ExtentRingBuf>,
    tx_bufs: Vec<ExtentRingBuf>,
    aux: Vec<AuxConnState>,
    extent_pool: ExtentFreeList,

    /// Tracks slots with non-empty extent buffers so snapshots never scan idle sockets!
    non_empty_bufs: Vec<u32>,
    buf_tracked: Vec<bool>,

    /// Tracks slots with pending TX data or ACKs so `drain_tx` is O(active) not O(total_conns)!
    tx_pending: Vec<u32>,
    tx_queued: Vec<bool>,

    /// Tracks slots with any armed timer deadline so `poll_timers` avoids scanning idle sockets!
    timer_active: Vec<u32>,
    timer_tracked: Vec<bool>,
    /// Lowered to every deadline armed (shared by the engine's shards); see
    /// [`crate::stack::NetStack::timer_armed`].
    pub timer_armed: Arc<AtomicU64>,

    /// O(1) open-addressing 4-tuple demux map (rebuilt from frozen `tuples` on restore).
    flow_map: FlowMap,
    /// Per-local-port index of live non-closed slots in this shard, used by `TcpEngine::bind`
    /// and ephemeral port allocation without scanning all slots or taking global locks on RX.
    local_ports: HashMap<u16, Vec<u32>>,
    free_list: Vec<u32>,
    next_slot: u32,
    live_count: usize,
    isn_counter: u32,

    // Latest monotonic clock value observed by this shard (microseconds), recorded in snapshots
    // so cross-host restore can rebase TSval offsets and active deadlines.
    last_clock_us: u64,

    // RFC 5961 Challenge ACK rate limiter:
    challenge_ack_epoch_sec: u64,
    challenge_ack_count_in_sec: u32,

    // Diagnostic counters:
    pub challenge_acks_sent: u64,
    pub challenge_acks_suppressed: u64,
    pub paws_drops: u64,
    pub segments_valid_in: u64,
    pub segments_invalid_in: u64,
    pub checksum_errors_in: u64,
    pub packets_processed: u64,
    pub recovery: RecoveryStats,
    loss_trace: Option<Vec<LossEvent>>,
}

impl TcpShard {
    pub fn with_capacity(shard_id: u16, cap: usize, config: TcpConfig) -> Self {
        let c = cap.max(64);
        Self {
            shard_id,
            config,
            schema_version: NetSchemaVersion::V1,
            v3_activated: false,
            headers: ColumnStore::with_capacity(c),
            tuples: ColumnStore::with_capacity(c),
            hot: ColumnStore::with_capacity(c),
            sack_cubic_rack: ColumnStore::with_capacity(c),
            buf_meta: ColumnStore::with_capacity(c),
            timers: ColumnStore::with_capacity(c),
            opts: ColumnStore::with_capacity(c),
            stats: ColumnStore::with_capacity(c),
            ecn_v2: None,
            rtt_ns_v3: None,
            rx_bufs: Vec::with_capacity(c.min(1024)),
            tx_bufs: Vec::with_capacity(c.min(1024)),
            aux: Vec::with_capacity(c.min(1024)),
            extent_pool: ExtentFreeList::default(),
            non_empty_bufs: Vec::new(),
            buf_tracked: Vec::with_capacity(c.min(1024)),
            tx_pending: Vec::new(),
            tx_queued: Vec::with_capacity(c.min(1024)),
            timer_active: Vec::new(),
            timer_tracked: Vec::with_capacity(c.min(1024)),
            timer_armed: Arc::new(AtomicU64::new(u64::MAX)),
            flow_map: FlowMap::with_capacity(c * 2),
            local_ports: HashMap::new(),
            free_list: Vec::new(),
            next_slot: 0,
            live_count: 0,
            isn_counter: 0x1020_3040u32.wrapping_add((shard_id as u32).wrapping_mul(0x0101_0101)),
            last_clock_us: 0,
            challenge_ack_epoch_sec: 0,
            challenge_ack_count_in_sec: 0,
            challenge_acks_sent: 0,
            challenge_acks_suppressed: 0,
            paws_drops: 0,
            segments_valid_in: 0,
            segments_invalid_in: 0,
            checksum_errors_in: 0,
            packets_processed: 0,
            recovery: RecoveryStats::default(),
            loss_trace: None,
        }
    }

    #[inline]
    pub fn live_count(&self) -> usize {
        self.live_count
    }

    #[inline]
    pub fn next_slot(&self) -> u32 {
        self.next_slot
    }

    #[inline]
    fn observe_clock(&mut self, now_us: u64) {
        self.last_clock_us = self.last_clock_us.max(now_us);
    }

    #[inline]
    pub fn last_clock_us(&self) -> u64 {
        self.last_clock_us
    }

    #[inline]
    pub fn gen_isn(&mut self, now_us: u64) -> u32 {
        self.isn_counter = self
            .isn_counter
            .wrapping_add(64_000)
            .wrapping_add((now_us >> 2) as u32);
        self.isn_counter
    }

    #[inline]
    fn read_generation(&self, idx: usize) -> u32 {
        u32::from_le_bytes(self.headers.row_bytes(idx).try_into().unwrap())
    }

    #[inline]
    fn write_generation(&mut self, idx: usize, generation: u32) {
        self.headers
            .row_bytes_mut(idx)
            .copy_from_slice(&generation.to_le_bytes());
    }

    #[inline]
    pub fn is_handle_live(&self, h: ConnHandle) -> bool {
        if h.shard != self.shard_id || !h.is_valid() {
            return false;
        }
        let idx = h.index as usize;
        idx < (self.next_slot as usize) && self.read_generation(idx) == h.generation
    }

    /// Allocate a fresh slot with odd generation and zeroed/default rows.
    pub fn alloc_slot(&mut self, rcv_cap: u32, snd_cap: u32) -> ConnHandle {
        let idx = if let Some(slot) = self.free_list.pop() {
            slot as usize
        } else {
            let slot = self.next_slot as usize;
            self.next_slot += 1;
            self.headers.ensure_row(slot);
            self.tuples.ensure_row(slot);
            self.hot.ensure_row(slot);
            self.sack_cubic_rack.ensure_row(slot);
            self.buf_meta.ensure_row(slot);
            self.timers.ensure_row(slot);
            self.opts.ensure_row(slot);
            self.stats.ensure_row(slot);
            if let Some(v2) = &mut self.ecn_v2 {
                v2.ensure_row(slot);
            }
            if let Some(v3) = &mut self.rtt_ns_v3 {
                v3.ensure_row(slot);
            }
            self.rx_bufs.push(ExtentRingBuf::new(rcv_cap as usize));
            self.tx_bufs.push(ExtentRingBuf::new(snd_cap as usize));
            self.aux.push(AuxConnState::default());
            self.buf_tracked.push(false);
            self.tx_queued.push(false);
            self.timer_tracked.push(false);
            slot
        };

        let prev_gen = self.read_generation(idx);
        let new_gen = if prev_gen == 0 {
            1
        } else if (prev_gen & 1) == 0 {
            prev_gen.wrapping_add(1)
        } else {
            prev_gen.wrapping_add(2)
        };
        let new_gen = if new_gen == 0 { 1 } else { new_gen };
        self.write_generation(idx, new_gen);

        self.rx_bufs[idx].clear(&mut self.extent_pool);
        self.rx_bufs[idx].set_capacity(rcv_cap as usize);
        self.tx_bufs[idx].clear(&mut self.extent_pool);
        self.tx_bufs[idx].set_capacity(snd_cap as usize);
        self.aux[idx] = AuxConnState::default();

        ConnTupleRow::default().encode(self.tuples.row_bytes_mut(idx));
        TcpHotRow::default().encode(self.hot.row_bytes_mut(idx));
        SackCubicRackRow {
            warm_flags: WARM_FLAG_FAST_CONV,
            pmtu: self.config.mtu,
            ..Default::default()
        }
        .encode(self.sack_cubic_rack.row_bytes_mut(idx));
        BufMetaRow {
            rx_cap: rcv_cap,
            tx_cap: snd_cap,
            rcv_auto_target: rcv_cap,
            ..Default::default()
        }
        .encode(self.buf_meta.row_bytes_mut(idx));
        TimersRow::default().encode(self.timers.row_bytes_mut(idx));
        TcpOptsRow::default().encode(self.opts.row_bytes_mut(idx));
        StatsRow::default().encode(self.stats.row_bytes_mut(idx));
        if let Some(v2) = &mut self.ecn_v2 {
            EcnTelemetryV2Row::default().encode(v2.row_bytes_mut(idx));
        }
        if let Some(v3) = &mut self.rtt_ns_v3 {
            RttNsV3Row::default().encode(v3.row_bytes_mut(idx));
        }

        self.live_count += 1;
        ConnHandle::new(self.shard_id, idx as u32, new_gen)
    }

    /// Release a slot back to the free list (bumping generation to even).
    pub fn free_slot(&mut self, h: ConnHandle) -> bool {
        if !self.is_handle_live(h) {
            return false;
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        if tuple.local_port != 0 && tuple.remote_port != 0 {
            let key = FlowKey {
                ip_version: tuple.ip_version,
                local_port: tuple.local_port,
                remote_port: tuple.remote_port,
                local_ip: tuple.local_ip,
                remote_ip: tuple.remote_ip,
            };
            if self.flow_map.get(&key) == Some(h) {
                self.flow_map.remove(&key);
            }
        }
        if tuple.local_port != 0 {
            self.unregister_local_port(tuple.local_port, h.index);
        }
        self.rx_bufs[idx].clear(&mut self.extent_pool);
        self.tx_bufs[idx].clear(&mut self.extent_pool);
        self.aux[idx] = AuxConnState::default();
        TcpHotRow::default().encode(self.hot.row_bytes_mut(idx));
        TimersRow::default().encode(self.timers.row_bytes_mut(idx));
        self.write_generation(idx, h.generation.wrapping_add(1));
        self.free_list.push(h.index);
        self.live_count = self.live_count.saturating_sub(1);
        true
    }

    #[inline]
    fn mark_buf_active(&mut self, idx: usize) {
        if !self.buf_tracked[idx] {
            self.buf_tracked[idx] = true;
            self.non_empty_bufs.push(idx as u32);
        }
    }

    #[inline]
    fn mark_tx_pending(&mut self, idx: usize) {
        if !self.tx_queued[idx] {
            self.tx_queued[idx] = true;
            self.tx_pending.push(idx as u32);
        }
    }

    /// Track `idx` for `poll_timers` and lower `timer_armed` to `deadline_us`, the earliest
    /// deadline the caller armed. Runs under the shard lock: a parked timer thread's wakeup
    /// protocol relies on that.
    #[inline]
    fn arm_timer(&mut self, idx: usize, deadline_us: u64) {
        if !self.timer_tracked[idx] {
            self.timer_tracked[idx] = true;
            self.timer_active.push(idx as u32);
        }
        if deadline_us > 0 && deadline_us < self.timer_armed.load(Ordering::SeqCst) {
            self.timer_armed.fetch_min(deadline_us, Ordering::SeqCst);
        }
    }

    /// Compute optimal RFC 7323 window scale shift (`0..=14`) for a receive buffer capacity.
    #[inline]
    pub fn calc_window_scale(rcvbuf: u32) -> u8 {
        let mut scale = 0u8;
        while scale < 14 && (65_535u32 << scale) < rcvbuf {
            scale += 1;
        }
        scale
    }

    /// Compute advertised MSS for a given IP version and interface MTU.
    #[inline]
    pub fn calc_local_mss(&self, ip_version: u8, maxseg_override: u16) -> u16 {
        let ip_hdr = if ip_version == 4 {
            IPV4_HDR_LEN
        } else {
            IPV6_HDR_LEN
        };
        let raw = self
            .config
            .mtu
            .saturating_sub((ip_hdr + TCP_MIN_HDR_LEN) as u32);
        let floor = if ip_version == 4 {
            PLPMTUD_BASE_MSS_V4 as u32
        } else {
            PLPMTUD_BASE_MSS_V6 as u32
        };
        let base = raw.max(floor).min(u16::MAX as u32) as u16;
        if maxseg_override > 0 {
            base.min(maxseg_override.max(88))
        } else {
            base
        }
    }

    /// Effective per-segment payload MSS accounting for negotiated peer MSS, PMTU, and TCP options.
    #[inline]
    fn effective_mss(
        &self,
        tuple: &ConnTupleRow,
        warm: &SackCubicRackRow,
        opts: &TcpOptsRow,
    ) -> u32 {
        let ip_hdr = if tuple.ip_version == 4 {
            IPV4_HDR_LEN as u32
        } else {
            IPV6_HDR_LEN as u32
        };
        let opt_overhead: u32 = if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            12
        } else {
            0
        };
        let peer_mss = if tuple.remote_mss > 0 {
            tuple.remote_mss as u32
        } else {
            536
        };
        let local_mss = if tuple.local_mss > 0 {
            tuple.local_mss as u32
        } else {
            self.calc_local_mss(tuple.ip_version, opts.maxseg_override) as u32
        };
        let mut mss = peer_mss.min(local_mss);
        if warm.pmtu > 0 {
            let pmtu_mss = warm.pmtu.saturating_sub(ip_hdr + TCP_MIN_HDR_LEN as u32);
            if pmtu_mss > 0 {
                mss = mss.min(pmtu_mss);
            }
        }
        if opts.maxseg_override > 0 {
            mss = mss.min(opts.maxseg_override as u32);
        }
        mss.saturating_sub(opt_overhead).max(64)
    }

    #[inline]
    fn current_tsval(&mut self, idx: usize, hot: &TcpHotRow, now_us: u64) -> u32 {
        self.observe_clock(now_us);
        let aux = &mut self.aux[idx];
        aux.tsval_clock_us = aux.tsval_clock_us.max(now_us);
        ((aux.tsval_clock_us / 1_000) as u32).wrapping_add(hot.ts_offset)
    }

    #[inline]
    fn control_frame_meta(&self, tuple: &ConnTupleRow, total_len: usize) -> NicFrameMeta {
        let mut nic_flags = 0u16;
        if self.config.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        if (tuple.flags & TUPLE_FLAG_DEDICATED_INGRESS) != 0 {
            nic_flags |= NIC_FLAG_DEDICATED_INGRESS;
        } else if (tuple.flags & TUPLE_FLAG_LOOPBACK) == 0 {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        NicFrameMeta::new(nic_flags, 0, total_len as u32)
    }

    #[inline]
    fn next_ipv4_id(&mut self, idx: usize) -> u16 {
        let id = self.aux[idx].ipv4_id_seq.wrapping_add(1);
        self.aux[idx].ipv4_id_seq = id;
        id
    }

    /// Recompute `hot.rcv_wnd` without EVER shrinking the advertised right window edge
    /// (`rcv_nxt + rcv_wnd`, RFC 9293 §3.8.6 / gVisor `TestNoWindowShrinking`).
    #[inline]
    fn recompute_rcv_wnd(&self, idx: usize, hot: &mut TcpHotRow, meta: &mut BufMetaRow) {
        let raw_avail = self.rx_bufs[idx].available() as u32;
        let candidate_edge = hot.rcv_nxt.wrapping_add(raw_avail);
        if seq_gt(candidate_edge, meta.rcv_max_adv_edge) {
            meta.rcv_max_adv_edge = candidate_edge;
            hot.rcv_wnd = raw_avail;
        } else {
            // Never shrink right edge; keep remaining distance to previously advertised edge!
            let remaining = if seq_gt(meta.rcv_max_adv_edge, hot.rcv_nxt) {
                meta.rcv_max_adv_edge.wrapping_sub(hot.rcv_nxt)
            } else {
                0
            };
            hot.rcv_wnd = remaining;
        }
    }

    #[inline]
    fn advertised_window_field(
        &self,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        meta: &mut BufMetaRow,
    ) -> u16 {
        let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tuple.rcv_wscale
        } else {
            0
        };
        let scaled = (hot.rcv_wnd >> shift).min(u16::MAX as u32);
        let eff_adv = scaled << shift;
        let edge = hot.rcv_nxt.wrapping_add(eff_adv);
        if seq_gt(edge, meta.rcv_max_adv_edge) {
            meta.rcv_max_adv_edge = edge;
        }
        scaled as u16
    }

    /// RFC 6298 EWMA RTT estimator (also dual-writes M8 V3 nanosecond RTT column when present!).
    fn update_rtt(
        &mut self,
        idx: usize,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        rtt_us: u32,
    ) {
        let sample = rtt_us.max(1_000);
        if hot.srtt_us == 0 {
            hot.srtt_us = sample;
            hot.rttvar_us = sample / 2;
        } else {
            let delta = hot.srtt_us.abs_diff(sample);
            hot.rttvar_us = (hot.rttvar_us * 3 + delta) / 4;
            hot.srtt_us = (hot.srtt_us * 7 + sample) / 8;
        }
        let rto = hot
            .srtt_us
            .saturating_add(hot.rttvar_us.saturating_mul(4).max(10_000))
            .clamp(self.config.min_rto_us, self.config.max_rto_us);
        hot.rto_us = rto;
        if warm.rack_min_rtt_us == 0 || sample < warm.rack_min_rtt_us {
            warm.rack_min_rtt_us = sample;
        }
        // Dual-write M8 Schema V3 nanosecond RTT column when present (supports canary rollback!).
        if let Some(v3) = &mut self.rtt_ns_v3 {
            let mut row = RttNsV3Row::decode(v3.row_bytes(idx));
            row.srtt_ns = (hot.srtt_us as u64) * 1_000;
            row.rttvar_ns = (hot.rttvar_us as u64) * 1_000;
            row.min_rtt_ns = (warm.rack_min_rtt_us as u64) * 1_000;
            row.rto_ns = (hot.rto_us as u64) * 1_000;
            row.encode(v3.row_bytes_mut(idx));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn abort_connection_locked(
        &mut self,
        h: ConnHandle,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        meta: &mut BufMetaRow,
        timers: &mut TimersRow,
        errno: i32,
        actions: &mut DeferredActions,
    ) {
        let idx = h.index as usize;
        hot.state = TcpState::Closed as u8;
        hot.flags &= !(HOT_FLAG_NEED_ACK | HOT_FLAG_FIN_QUEUED);
        meta.last_error = errno;
        *timers = TimersRow::default();
        self.tx_bufs[idx].clear(&mut self.extent_pool);
        meta.tx_len = 0;
        self.aux[idx].ooo.clear();
        self.aux[idx].scoreboard.reset();
        self.aux[idx].sent.clear();
        self.aux[idx].hystart = None;
        self.remove_from_flow_map(tuple, h);
        hot.encode(self.hot.row_bytes_mut(idx));
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        timers.encode(self.timers.row_bytes_mut(idx));
        actions.push_wake(
            h.wait_token(),
            Readiness::ERR | Readiness::HUP | Readiness::IN | Readiness::OUT,
        );
        if (hot.flags & HOT_FLAG_USER_CLOSED) != 0 {
            self.free_slot(h);
        }
    }

    fn register_local_port(&mut self, local_port: u16, slot: u32) {
        if local_port == 0 {
            return;
        }
        let slots = self.local_ports.entry(local_port).or_default();
        if !slots.contains(&slot) {
            slots.push(slot);
        }
    }

    fn unregister_local_port(&mut self, local_port: u16, slot: u32) {
        if local_port == 0 {
            return;
        }
        if let Some(slots) = self.local_ports.get_mut(&local_port) {
            slots.retain(|&s| s != slot);
            if slots.is_empty() {
                self.local_ports.remove(&local_port);
            }
        }
    }

    /// Check whether any live non-closed connection in this shard conflicts with binding
    /// `(ip, port)` under Linux `inet_csk_bind_conflict` rules.
    ///
    /// - `TIME_WAIT` sockets conflict unless the caller sets `SO_REUSEADDR` (or both set `SO_REUSEPORT`).
    /// - Other live states (`FIN_WAIT2`, `FIN_WAIT1`, `ESTABLISHED`, etc.) conflict unless BOTH
    ///   sockets set `SO_REUSEADDR` or BOTH set `SO_REUSEPORT`.
    pub fn has_port_conflict(
        &self,
        ip: &IpAddrBytes,
        port: u16,
        reuse_addr: bool,
        reuse_port: bool,
        v6only: bool,
    ) -> bool {
        let Some(slots) = self.local_ports.get(&port) else {
            return false;
        };
        for &slot in slots {
            let idx = slot as usize;
            if (self.read_generation(idx) & 1) == 0 {
                continue;
            }
            let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let state = hot.tcp_state();
            if state == TcpState::Closed {
                continue;
            }
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let ex_ip = tuple.local_addr();
            if !addrs_overlap(ip, v6only, &ex_ip) {
                continue;
            }
            let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
            let ex_reuse_addr = (opts.opt_flags & OPT_FLAG_REUSEADDR) != 0;
            let ex_reuse_port = (opts.opt_flags & OPT_FLAG_REUSEPORT) != 0;
            if state == TcpState::TimeWait {
                if !reuse_addr && !(reuse_port && ex_reuse_port) {
                    return true;
                }
            } else if !(reuse_addr && ex_reuse_addr) && !(reuse_port && ex_reuse_port) {
                return true;
            }
        }
        false
    }

    /// Collect all `(local_ip, local_port)` pairs currently held by live non-closed connections
    /// in this shard (including `TIME_WAIT` and `FIN_WAIT2`) for ephemeral port selection.
    pub fn collect_local_ports(&self, out: &mut Vec<(IpAddrBytes, u16)>) {
        for (&port, slots) in &self.local_ports {
            for &slot in slots {
                let idx = slot as usize;
                if (self.read_generation(idx) & 1) == 0 {
                    continue;
                }
                let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
                if hot.tcp_state() == TcpState::Closed {
                    continue;
                }
                let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
                out.push((tuple.local_addr(), port));
            }
        }
    }

    fn remove_from_flow_map(&mut self, tuple: &ConnTupleRow, h: ConnHandle) {
        if tuple.local_port != 0 && tuple.remote_port != 0 {
            let key = FlowKey {
                ip_version: tuple.ip_version,
                local_port: tuple.local_port,
                remote_port: tuple.remote_port,
                local_ip: tuple.local_ip,
                remote_ip: tuple.remote_ip,
            };
            if self.flow_map.get(&key) == Some(h) {
                self.flow_map.remove(&key);
            }
        }
        if tuple.local_port != 0 {
            self.unregister_local_port(tuple.local_port, h.index);
        }
    }
}

trait SeqMinExt {
    fn min_seq(self, other: Self) -> Self;
    fn max_seq(self, other: Self) -> Self;
}

impl SeqMinExt for u32 {
    #[inline]
    fn min_seq(self, other: Self) -> Self {
        if seq_lt(self, other) { self } else { other }
    }

    #[inline]
    fn max_seq(self, other: Self) -> Self {
        if seq_gt(self, other) { self } else { other }
    }
}

/// Returns `true` if a new bind address `(new_ip, new_v6only)` overlaps an existing shard
/// connection's concrete local wire address `ex_ip` (IPv4 or pure IPv6).
pub(crate) fn addrs_overlap(new_ip: &IpAddrBytes, new_v6only: bool, ex_ip: &IpAddrBytes) -> bool {
    if new_ip.version == 4 {
        ex_ip.version == 4
            && (new_ip.is_unspecified()
                || ex_ip.is_unspecified()
                || new_ip.v4_octets() == ex_ip.v4_octets())
    } else if let Some(mapped) = new_ip.to_v4_mapped() {
        ex_ip.version == 4
            && (mapped.is_unspecified()
                || ex_ip.is_unspecified()
                || mapped.octets() == ex_ip.v4_octets())
    } else if new_ip.is_unspecified() {
        ex_ip.version == 6 || !new_v6only
    } else {
        ex_ip.version == 6 && (ex_ip.is_unspecified() || new_ip.bytes == ex_ip.bytes)
    }
}
