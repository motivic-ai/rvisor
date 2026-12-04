//! Single flow-hash-sharded columnar TCP table and full RFC 9293 + modern Linux
//! TCP state machine.
//!
//! Each [`TcpShard`] is self-contained with **zero cross-shard lock dependencies**:
//! - Fixed-width plain-data columns (`ColumnStore`) with per-4 KiB-page dirty bitmaps.
//! - Lazy 4 KiB CoW extent-backed RX/TX ring buffers + per-shard [`ExtentFreeList`].
//! - Zero-copy scatter-gather TX serialization directly into [`TxFrameSink`] (including
//!   up to 64 KiB GSO frames).
//! - Explicit deferred wake events (`DeferredActions`) returned to callers after unlocking.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{DeferredActions, Readiness, SandboxEpoch, SnapshotError, net_errno};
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

/// Compute `TCP_USER_TIMEOUT` abort deadline in microseconds, or `0` if unarmed.
#[inline]
fn user_timeout_deadline_us(timers: &TimersRow, opts: &TcpOptsRow) -> u64 {
    if opts.user_timeout_ms > 0 && timers.user_timeout_start_us > 0 {
        timers
            .user_timeout_start_us
            .saturating_add((opts.user_timeout_ms as u64) * 1_000)
    } else {
        0
    }
}

/// Rebase an armed future deadline (`0` = disarmed) from `src_now_us` onto `dst_now_us`.
/// Already-expired deadlines clamp to `dst_now_us.max(1)` so they fire immediately without
/// underflowing or becoming `0` (disarmed).
#[inline]
fn rebase_deadline(deadline_us: u64, src_now_us: u64, dst_now_us: u64) -> u64 {
    if deadline_us == 0 {
        return 0;
    }
    let delta = (dst_now_us as i128) - (src_now_us as i128);
    let shifted = (deadline_us as i128) + delta;
    let floor = dst_now_us.max(1) as i128;
    if shifted <= floor {
        floor as u64
    } else if shifted >= u64::MAX as i128 {
        u64::MAX
    } else {
        shifted as u64
    }
}

/// Rebase a recorded past timestamp (`0` = unset) from `src_now_us` onto `dst_now_us`.
/// Clamps to `[1, u64::MAX]` so a recorded timestamp never underflows to `0` (unset).
#[inline]
fn rebase_past_timestamp(ts_us: u64, src_now_us: u64, dst_now_us: u64) -> u64 {
    if ts_us == 0 {
        return 0;
    }
    let delta = (dst_now_us as i128) - (src_now_us as i128);
    let shifted = (ts_us as i128) + delta;
    shifted.clamp(1, u64::MAX as i128) as u64
}

/// Rebase RFC 7323 `ts_offset` so `((dst_now_us / 1000) + new_offset) == ((src_now_us / 1000) + old_offset)`.
#[inline]
fn rebase_ts_offset(ts_offset: u32, src_now_us: u64, dst_now_us: u64) -> u32 {
    ts_offset
        .wrapping_add((src_now_us / 1_000) as u32)
        .wrapping_sub((dst_now_us / 1_000) as u32)
}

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

    /// Directly insert a pre-established connection (used by benchmarks and loopback tests).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_established(
        &mut self,
        local_ip: IpAddrBytes,
        local_port: u16,
        remote_ip: IpAddrBytes,
        remote_port: u16,
        iss: u32,
        irs: u32,
        sandbox_epoch: SandboxEpoch,
        now_us: u64,
    ) -> ConnHandle {
        self.observe_clock(now_us);
        let rcv_cap = self.config.default_rcvbuf;
        let snd_cap = self.config.default_sndbuf;
        let h = self.alloc_slot(rcv_cap, snd_cap);
        let idx = h.index as usize;
        let local_mss = self.calc_local_mss(local_ip.version, 0);
        let wscale = if self.config.enable_window_scaling {
            self.config.rcv_wscale(rcv_cap, 0)
        } else {
            0
        };

        let mut flags = 0u16;
        if self.config.enable_sack {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if self.config.enable_timestamps {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        if self.config.enable_window_scaling {
            flags |= TUPLE_FLAG_WSCALE_ENABLED;
        }
        if local_ip.is_loopback() && remote_ip.is_loopback() {
            flags |= TUPLE_FLAG_LOOPBACK;
        }

        let tuple = ConnTupleRow {
            ip_version: local_ip.version,
            snd_wscale: wscale,
            rcv_wscale: wscale,
            domain: if local_ip.version == 4 { 2 } else { 10 },
            local_port,
            remote_port,
            local_mss,
            remote_mss: local_mss,
            flags,
            cc_algo: self.config.default_cc as u8,
            ttl: 64,
            local_ip: local_ip.bytes,
            remote_ip: remote_ip.bytes,
            sandbox_epoch: sandbox_epoch.raw(),
            listener_id: 0,
            iss,
        };
        tuple.encode(self.tuples.row_bytes_mut(idx));

        let eff_mss = (local_mss as u32)
            .saturating_sub(if self.config.enable_timestamps { 12 } else { 0 })
            .max(64);
        let init_cwnd = INITIAL_CWND_SEGS
            .saturating_mul(eff_mss)
            .max(snd_cap.min(10 * eff_mss));
        let hot = TcpHotRow {
            state: TcpState::Established as u8,
            flags: 0,
            dup_acks: 0,
            ca_state: CaState::Open as u8,
            snd_una: iss,
            snd_nxt: iss,
            snd_wnd: rcv_cap,
            snd_wl1: irs,
            snd_wl2: iss,
            rcv_nxt: irs,
            rcv_wnd: rcv_cap,
            ts_recent: 0,
            last_ack_sent: irs,
            cwnd: init_cwnd,
            ssthresh: u32::MAX / 2,
            srtt_us: 20_000,
            rttvar_us: 10_000,
            rto_us: self.config.min_rto_us,
            ts_offset: (idx as u32).wrapping_mul(17),
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let meta = BufMetaRow {
            rx_len: 0,
            rx_cap: rcv_cap,
            tx_len: 0,
            tx_cap: snd_cap,
            max_snd_wnd: rcv_cap,
            rcv_auto_target: rcv_cap,
            last_error: 0,
            rcv_max_adv_edge: irs.wrapping_add(rcv_cap),
        };
        meta.encode(self.buf_meta.row_bytes_mut(idx));

        self.aux[idx].scoreboard = SackScoreboard::new(eff_mss);
        self.aux[idx].last_ts_update_us = now_us;

        self.flow_map.insert(
            FlowKey::new(&local_ip, local_port, &remote_ip, remote_port),
            h,
        );
        self.register_local_port(local_port, h.index);
        h
    }

    /// Initiate an active TCP open (`connect`): transitions to `SynSent` and emits initial `SYN`.
    #[allow(clippy::too_many_arguments)]
    pub fn initiate_connect(
        &mut self,
        h: ConnHandle,
        local_ip: IpAddrBytes,
        local_port: u16,
        remote_ip: IpAddrBytes,
        remote_port: u16,
        domain: u8,
        sandbox_epoch: SandboxEpoch,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<(), Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let prev_state = TcpHotRow::decode(self.hot.row_bytes(idx)).tcp_state();
        match prev_state {
            TcpState::Closed => {}
            TcpState::SynSent | TcpState::SynReceived => return Err(net_errno::EALREADY),
            _ => return Err(net_errno::EISCONN),
        }

        let iss = self.gen_isn(now_us);
        let rcv_cap = self.rx_bufs[idx].capacity() as u32;
        let local_mss = self.calc_local_mss(local_ip.version, opts.maxseg_override);
        let rcv_wscale = if self.config.enable_window_scaling {
            self.config.rcv_wscale(rcv_cap, opts.opt_flags)
        } else {
            0
        };

        let mut flags = tuple.flags & TUPLE_FLAG_V6ONLY;
        if self.config.enable_sack {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if self.config.enable_timestamps {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        if self.config.enable_window_scaling {
            flags |= TUPLE_FLAG_WSCALE_ENABLED;
        }
        if self.config.enable_ecn {
            flags |= TUPLE_FLAG_ECN_NEGOTIATED;
        }
        if local_ip.is_loopback() && remote_ip.is_loopback() {
            flags |= TUPLE_FLAG_LOOPBACK;
        }

        tuple.ip_version = local_ip.version;
        tuple.domain = domain;
        tuple.local_ip = local_ip.bytes;
        tuple.remote_ip = remote_ip.bytes;
        tuple.local_port = local_port;
        tuple.remote_port = remote_port;
        tuple.local_mss = local_mss;
        tuple.remote_mss = 536;
        tuple.rcv_wscale = rcv_wscale;
        tuple.snd_wscale = 0;
        tuple.flags = flags;
        if tuple.ttl == 0 {
            tuple.ttl = 64;
        }
        tuple.sandbox_epoch = sandbox_epoch.raw();
        tuple.iss = iss;
        tuple.encode(self.tuples.row_bytes_mut(idx));

        let ts_offset = (iss ^ (idx as u32).wrapping_mul(0x9e37)) & 0x00ff_ffff;
        let hot = TcpHotRow {
            state: TcpState::SynSent as u8,
            flags: 0,
            dup_acks: 0,
            ca_state: CaState::Open as u8,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            snd_wnd: 0,
            snd_wl1: 0,
            snd_wl2: iss,
            rcv_nxt: 0,
            rcv_wnd: rcv_cap,
            ts_recent: 0,
            last_ack_sent: 0,
            cwnd: INITIAL_CWND_SEGS.saturating_mul(local_mss as u32),
            ssthresh: u32::MAX / 2,
            srtt_us: 0,
            rttvar_us: 0,
            rto_us: DEFAULT_INITIAL_RTO_US,
            ts_offset,
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        timers.rto_deadline_us = now_us.saturating_add(DEFAULT_INITIAL_RTO_US as u64);
        timers.last_activity_us = now_us;
        if opts.user_timeout_ms > 0 {
            timers.user_timeout_start_us = now_us;
        }
        timers.encode(self.timers.row_bytes_mut(idx));
        self.arm_timer(idx, self.slot_deadline_us(idx).unwrap_or(0));

        self.flow_map.insert(
            FlowKey::new(&local_ip, local_port, &remote_ip, remote_port),
            h,
        );
        self.register_local_port(local_port, h.index);

        self.emit_syn(idx, &tuple, &hot, now_us, false, sink);
        Ok(())
    }

    /// Create a passive child connection upon receiving a `SYN` on a listener (`SynReceived`)
    /// and emit `SYN|ACK`.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_passive_syn(
        &mut self,
        listener_id: u32,
        domain: u8,
        seg: &ParsedTcpSegment<'_>,
        listener_opts: TcpOptsRow,
        listener_rcvbuf: u32,
        listener_sndbuf: u32,
        listener_cc: CongestionAlgo,
        dedicated_ingress: bool,
        sandbox_epoch: SandboxEpoch,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> ConnHandle {
        self.observe_clock(now_us);
        let h = self.alloc_slot(listener_rcvbuf, listener_sndbuf);
        let idx = h.index as usize;
        let iss = self.gen_isn(now_us);
        let irs = seg.seq;
        let local_mss = self.calc_local_mss(seg.dst_ip.version, listener_opts.maxseg_override);
        let peer_mss = seg.options.mss.unwrap_or(536).max(88);

        let wscale_neg = self.config.enable_window_scaling && seg.options.window_scale.is_some();
        let sack_neg = self.config.enable_sack && seg.options.sack_permitted;
        let ts_neg = self.config.enable_timestamps && seg.options.timestamp.is_some();
        let ecn_neg =
            self.config.enable_ecn && (seg.flags & (TCP_ECE | TCP_CWR)) == (TCP_ECE | TCP_CWR);

        let rcv_wscale = if wscale_neg {
            self.config
                .rcv_wscale(listener_rcvbuf, listener_opts.opt_flags)
        } else {
            0
        };
        let snd_wscale = if wscale_neg {
            seg.options.window_scale.unwrap_or(0).min(14)
        } else {
            0
        };

        let mut flags = TUPLE_FLAG_PASSIVE_OPEN;
        if sack_neg {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if ts_neg {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        if wscale_neg {
            flags |= TUPLE_FLAG_WSCALE_ENABLED;
        }
        if ecn_neg {
            flags |= TUPLE_FLAG_ECN_NEGOTIATED;
        }
        if dedicated_ingress {
            flags |= TUPLE_FLAG_DEDICATED_INGRESS;
        }
        if seg.dst_ip.is_loopback() && seg.src_ip.is_loopback() {
            flags |= TUPLE_FLAG_LOOPBACK;
        }

        let tuple = ConnTupleRow {
            ip_version: seg.dst_ip.version,
            snd_wscale,
            rcv_wscale,
            domain,
            local_port: seg.dst_port,
            remote_port: seg.src_port,
            local_mss,
            remote_mss: peer_mss,
            flags,
            cc_algo: listener_cc as u8,
            ttl: 64,
            local_ip: seg.dst_ip.bytes,
            remote_ip: seg.src_ip.bytes,
            sandbox_epoch: sandbox_epoch.raw(),
            listener_id,
            iss,
        };
        tuple.encode(self.tuples.row_bytes_mut(idx));
        listener_opts.encode(self.opts.row_bytes_mut(idx));

        let eff_mss = (local_mss.min(peer_mss) as u32)
            .saturating_sub(if ts_neg { 12 } else { 0 })
            .max(64);
        let ts_recent = seg.options.timestamp.map(|(v, _)| v).unwrap_or(0);
        let rcv_nxt = irs.wrapping_add(1);
        let ts_offset = (iss ^ (idx as u32).wrapping_mul(0x517c)) & 0x00ff_ffff;

        let hot = TcpHotRow {
            state: TcpState::SynReceived as u8,
            flags: 0,
            dup_acks: 0,
            ca_state: CaState::Open as u8,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            // RFC 7323 §2.2: SYN window is NEVER scaled.
            snd_wnd: seg.window as u32,
            snd_wl1: irs,
            snd_wl2: iss,
            rcv_nxt,
            rcv_wnd: listener_rcvbuf,
            ts_recent,
            last_ack_sent: rcv_nxt,
            cwnd: INITIAL_CWND_SEGS.saturating_mul(eff_mss),
            ssthresh: u32::MAX / 2,
            srtt_us: 0,
            rttvar_us: 0,
            rto_us: DEFAULT_INITIAL_RTO_US,
            ts_offset,
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let meta = BufMetaRow {
            rx_len: 0,
            rx_cap: listener_rcvbuf,
            tx_len: 0,
            tx_cap: listener_sndbuf,
            max_snd_wnd: seg.window as u32,
            rcv_auto_target: listener_rcvbuf,
            last_error: 0,
            rcv_max_adv_edge: rcv_nxt.wrapping_add(listener_rcvbuf),
        };
        meta.encode(self.buf_meta.row_bytes_mut(idx));

        let timers = TimersRow {
            rto_deadline_us: now_us.saturating_add(DEFAULT_INITIAL_RTO_US as u64),
            last_activity_us: now_us,
            ..TimersRow::default()
        };
        timers.encode(self.timers.row_bytes_mut(idx));
        self.arm_timer(idx, timers.rto_deadline_us);

        self.aux[idx].scoreboard = SackScoreboard::new(eff_mss);
        self.aux[idx].last_ts_update_us = now_us;
        if listener_opts.defer_accept_secs > 0 {
            self.aux[idx].deferred_accept_waiting = true;
        }

        self.flow_map.insert(
            FlowKey::new(&seg.dst_ip, seg.dst_port, &seg.src_ip, seg.src_port),
            h,
        );
        self.register_local_port(seg.dst_port, h.index);

        self.emit_syn(idx, &tuple, &hot, now_us, true, sink);
        h
    }

    /// Reconstruct an already-established passive child from a verified stateless SYN cookie ACK.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_syn_cookie_ack(
        &mut self,
        listener_id: u32,
        domain: u8,
        seg: &ParsedTcpSegment<'_>,
        peer_mss: u16,
        snd_wscale: Option<u8>,
        sack_permitted: bool,
        ts_enabled: bool,
        listener_opts: TcpOptsRow,
        listener_rcvbuf: u32,
        listener_sndbuf: u32,
        listener_cc: CongestionAlgo,
        dedicated_ingress: bool,
        sandbox_epoch: SandboxEpoch,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> ConnHandle {
        self.observe_clock(now_us);
        let h = self.alloc_slot(listener_rcvbuf, listener_sndbuf);
        let idx = h.index as usize;
        let iss = seg.ack.wrapping_sub(1);
        let local_mss = self.calc_local_mss(seg.dst_ip.version, listener_opts.maxseg_override);
        let wscale_neg = self.config.enable_window_scaling && snd_wscale.is_some();
        let rcv_wscale = if wscale_neg {
            self.config
                .rcv_wscale(listener_rcvbuf, listener_opts.opt_flags)
        } else {
            0
        };
        let peer_ws = snd_wscale.unwrap_or(0).min(14);

        let mut flags = TUPLE_FLAG_PASSIVE_OPEN | TUPLE_FLAG_SYN_COOKIE_BORN;
        if sack_permitted && self.config.enable_sack {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if ts_enabled && self.config.enable_timestamps {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        if wscale_neg {
            flags |= TUPLE_FLAG_WSCALE_ENABLED;
        }
        if dedicated_ingress {
            flags |= TUPLE_FLAG_DEDICATED_INGRESS;
        }
        if seg.dst_ip.is_loopback() && seg.src_ip.is_loopback() {
            flags |= TUPLE_FLAG_LOOPBACK;
        }

        let tuple = ConnTupleRow {
            ip_version: seg.dst_ip.version,
            snd_wscale: peer_ws,
            rcv_wscale,
            domain,
            local_port: seg.dst_port,
            remote_port: seg.src_port,
            local_mss,
            remote_mss: peer_mss,
            flags,
            cc_algo: listener_cc as u8,
            ttl: 64,
            local_ip: seg.dst_ip.bytes,
            remote_ip: seg.src_ip.bytes,
            sandbox_epoch: sandbox_epoch.raw(),
            listener_id,
            iss,
        };
        tuple.encode(self.tuples.row_bytes_mut(idx));
        listener_opts.encode(self.opts.row_bytes_mut(idx));

        let eff_mss = (local_mss.min(peer_mss) as u32)
            .saturating_sub(if (flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                12
            } else {
                0
            })
            .max(64);
        let scaled_wnd = (seg.window as u32) << (if wscale_neg { peer_ws } else { 0 });
        let ts_recent = seg.options.timestamp.map(|(v, _)| v).unwrap_or(0);

        let hot = TcpHotRow {
            state: TcpState::Established as u8,
            flags: 0,
            dup_acks: 0,
            ca_state: CaState::Open as u8,
            snd_una: seg.ack,
            snd_nxt: seg.ack,
            snd_wnd: scaled_wnd,
            snd_wl1: seg.seq,
            snd_wl2: seg.ack,
            rcv_nxt: seg.seq,
            rcv_wnd: listener_rcvbuf,
            ts_recent,
            last_ack_sent: seg.seq,
            cwnd: INITIAL_CWND_SEGS.saturating_mul(eff_mss),
            ssthresh: u32::MAX / 2,
            srtt_us: 20_000,
            rttvar_us: 10_000,
            rto_us: self.config.min_rto_us,
            ts_offset: 0,
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let meta = BufMetaRow {
            rx_len: 0,
            rx_cap: listener_rcvbuf,
            tx_len: 0,
            tx_cap: listener_sndbuf,
            max_snd_wnd: scaled_wnd,
            rcv_auto_target: listener_rcvbuf,
            last_error: 0,
            rcv_max_adv_edge: seg.seq.wrapping_add(listener_rcvbuf),
        };
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        self.aux[idx].scoreboard = SackScoreboard::new(eff_mss);
        self.aux[idx].last_ts_update_us = now_us;

        self.flow_map.insert(
            FlowKey::new(&seg.dst_ip, seg.dst_port, &seg.src_ip, seg.src_port),
            h,
        );
        self.register_local_port(seg.dst_port, h.index);

        // If the completing ACK also carried payload or FIN, process it immediately.
        if !seg.payload.is_empty() || (seg.flags & TCP_FIN) != 0 {
            let _ = self.process_for_handle(h, seg, now_us, sink, actions, false);
        }
        h
    }

    // ========================================================================
    // Inbound Segment Processing (RFC 9293 + 7323 + 5961 + 2018/6675 + 8985)
    // ========================================================================

    /// Lookup flow in this shard's O(1) `FlowMap` and process an incoming TCP segment.
    ///
    /// When `batch_mode` is `true` (bulk RX batch), clean in-order data ACKs may be
    /// coalesced until the end of the batch (`flush_pending_tx`).
    #[inline]
    pub fn on_segment(
        &mut self,
        seg: &ParsedTcpSegment<'_>,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
        batch_mode: bool,
    ) -> SegmentOutcome {
        self.observe_clock(now_us);
        let key = FlowKey::new(&seg.dst_ip, seg.dst_port, &seg.src_ip, seg.src_port);
        let Some(h) = self.flow_map.get(&key) else {
            return SegmentOutcome::NoMatchingFlow;
        };
        if !self.is_handle_live(h) {
            self.flow_map.remove(&key);
            return SegmentOutcome::NoMatchingFlow;
        }
        self.process_for_handle(h, seg, now_us, sink, actions, batch_mode)
    }

    fn process_for_handle(
        &mut self,
        h: ConnHandle,
        seg: &ParsedTcpSegment<'_>,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
        batch_mode: bool,
    ) -> SegmentOutcome {
        let idx = h.index as usize;
        self.packets_processed += 1;
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let state = hot.tcp_state();

        if state == TcpState::Closed {
            return SegmentOutcome::NoMatchingFlow;
        }

        // Update stats.
        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_in += 1;
        stats.bytes_in += seg.payload.len() as u64;
        stats.encode(self.stats.row_bytes_mut(idx));

        // --------------------------------------------------------------------
        // State 1: SYN_SENT (Active Open & Simultaneous Open / Self-Connect)
        // --------------------------------------------------------------------
        if state == TcpState::SynSent {
            return self.on_segment_syn_sent(h, &mut tuple, &mut hot, seg, now_us, sink, actions);
        }

        // --------------------------------------------------------------------
        // State 2: TIME_WAIT (2MSL, RFC 1337 RST ignore, dup-FIN extend, SYN reuse)
        // --------------------------------------------------------------------
        if state == TcpState::TimeWait {
            return self.on_segment_time_wait(h, &tuple, &mut hot, seg, now_us, sink);
        }

        // --------------------------------------------------------------------
        // Synchronized & SYN_RECEIVED States
        // --------------------------------------------------------------------
        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let orig_warm = warm;
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let orig_meta = meta;
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let orig_timers = timers;
        let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let orig_opts = opts;

        // 1. Sequence acceptability check (RFC 9293 §3.10.7.4).
        let seg_len = seg.seg_len();
        let rcv_wnd = hot.rcv_wnd;
        let acceptable = if seg_len == 0 && rcv_wnd == 0 {
            seg.seq == hot.rcv_nxt
        } else if seg_len == 0 && rcv_wnd > 0 {
            seq_ge(seg.seq, hot.rcv_nxt) && seq_lt(seg.seq, hot.rcv_nxt.wrapping_add(rcv_wnd))
        } else if seg_len > 0 && rcv_wnd == 0 {
            false
        } else {
            let seg_end = seg.seq.wrapping_add(seg_len.saturating_sub(1));
            let wnd_end = hot.rcv_nxt.wrapping_add(rcv_wnd);
            (seq_ge(seg.seq, hot.rcv_nxt) && seq_lt(seg.seq, wnd_end))
                || (seq_ge(seg_end, hot.rcv_nxt) && seq_lt(seg_end, wnd_end))
        };

        // 2. RFC 5961 §3.2 RST validation BEFORE PAWS!
        if (seg.flags & TCP_RST) != 0 {
            if !acceptable {
                // Out-of-window RST: silently drop!
                self.segments_invalid_in += 1;
                return SegmentOutcome::Handled;
            }
            if seg.seq == hot.rcv_nxt {
                // Exact match RST -> abort connection immediately!
                self.segments_valid_in += 1;
                self.abort_connection_locked(
                    h,
                    &tuple,
                    &mut hot,
                    &mut meta,
                    &mut timers,
                    net_errno::ECONNRESET.0,
                    actions,
                );
                return SegmentOutcome::Handled;
            }
            // In-window but non-exact RST -> RFC 5961 Challenge ACK!
            self.segments_valid_in += 1;
            self.maybe_send_challenge_ack(idx, &tuple, &hot, now_us, sink);
            return SegmentOutcome::Handled;
        }

        // 3. RFC 7323 §5 PAWS check (for non-RST segments when Timestamps negotiated).
        let ts_recent_fresh =
            now_us.saturating_sub(self.aux[idx].last_ts_update_us) < PAWS_IDLE_EXEMPT_US;
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0
            && state.is_synchronized()
            && let Some((tsval, _)) = seg.options.timestamp
            && hot.ts_recent != 0
            && ts_recent_fresh
            && seq_lt(tsval.wrapping_add(PAWS_WINDOW), hot.ts_recent)
            && !Self::paws_disordered_ack(&tuple, &hot, seg, tsval)
        {
            self.paws_drops += 1;
            self.segments_invalid_in += 1;
            self.maybe_send_challenge_ack(idx, &tuple, &hot, now_us, sink);
            return SegmentOutcome::Handled;
        }

        if !acceptable {
            self.segments_invalid_in += 1;
            if state == TcpState::SynReceived {
                // RFC 9293 + RFC 5961 §7: unacceptable non-RST in SYN_RECEIVED -> rate-limited ACK.
                if self.consume_challenge_ack_budget(now_us) {
                    self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                }
            } else {
                // Out-of-window segment (e.g. keepalive probe or old duplicate): rate-limited ACK.
                if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 && !seg.payload.is_empty() {
                    let end = seg.seq.wrapping_add(seg.payload.len() as u32);
                    if seq_le(end, hot.rcv_nxt) {
                        self.aux[idx].ooo.record_dsack(seg.seq, end);
                    }
                }
                if self.consume_challenge_ack_budget(now_us) {
                    self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                }
            }
            hot.encode(self.hot.row_bytes_mut(idx));
            if meta != orig_meta {
                meta.encode(self.buf_meta.row_bytes_mut(idx));
            }
            if timers != orig_timers {
                timers.encode(self.timers.row_bytes_mut(idx));
            }
            return SegmentOutcome::Handled;
        }

        self.segments_valid_in += 1;

        // 4. RFC 5961 §4.2 SYN in synchronized state -> Challenge ACK!
        if (seg.flags & TCP_SYN) != 0 && state.is_synchronized() {
            self.maybe_send_challenge_ack(idx, &tuple, &hot, now_us, sink);
            return SegmentOutcome::Handled;
        }

        // Non-ACK segment in synchronized / SYN_RECEIVED states is dropped.
        if (seg.flags & TCP_ACK) == 0 {
            return SegmentOutcome::Handled;
        }

        // Update timestamp recent per RFC 7323 §4.3; an outdated one (§5.5) is replaced.
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0
            && let Some((tsval, _)) = seg.options.timestamp
            && seq_le(seg.seq, hot.last_ack_sent)
            && (seq_ge(tsval, hot.ts_recent) || !ts_recent_fresh)
        {
            hot.ts_recent = tsval;
            self.aux[idx].last_ts_update_us = now_us;
        }

        // ECN: CE mark in IP header sets ECN-Echo on outgoing ACKs.
        if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 && (seg.dscp_ecn & 0x03) == 0x03 {
            warm.warm_flags |= WARM_FLAG_ECN_ECHO;
            if let Some(v2) = &mut self.ecn_v2 {
                let mut ecn_row = EcnTelemetryV2Row::decode(v2.row_bytes(idx));
                ecn_row.ecn_ce_marks = ecn_row.ecn_ce_marks.saturating_add(1);
                ecn_row.encode(v2.row_bytes_mut(idx));
            }
        }
        if (seg.flags & TCP_CWR) != 0 {
            warm.warm_flags &= !WARM_FLAG_ECN_ECHO;
        }

        let mut outcome = SegmentOutcome::Handled;
        let mut wake_mask = Readiness::EMPTY;

        // --------------------------------------------------------------------
        // 5. Handle ACK field
        // --------------------------------------------------------------------
        if state == TcpState::SynReceived {
            if seq_gt(seg.ack, hot.snd_una) && seq_le(seg.ack, hot.snd_nxt) {
                // 3-way handshake complete!
                hot.snd_una = seg.ack;
                hot.state = TcpState::Established as u8;
                let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                    tuple.snd_wscale
                } else {
                    0
                };
                hot.snd_wnd = (seg.window as u32) << shift;
                hot.snd_wl1 = seg.seq;
                hot.snd_wl2 = seg.ack;
                meta.max_snd_wnd = meta.max_snd_wnd.max(hot.snd_wnd);
                timers.rto_deadline_us = 0;
                warm.rto_count = 0;
                // Measure handshake RTT!
                if timers.last_activity_us > 0 && now_us > timers.last_activity_us {
                    let rtt_us = (now_us - timers.last_activity_us).min(u32::MAX as u64) as u32;
                    self.update_rtt(idx, &mut hot, &mut warm, rtt_us);
                }
                if (tuple.flags & TUPLE_FLAG_PASSIVE_OPEN) != 0 && tuple.listener_id != 0 {
                    if !self.aux[idx].deferred_accept_waiting || !seg.payload.is_empty() {
                        self.aux[idx].deferred_accept_waiting = false;
                        outcome = SegmentOutcome::PassiveEstablished {
                            listener_id: tuple.listener_id,
                            child: h,
                        };
                    }
                } else {
                    wake_mask |= Readiness::OUT;
                }
            } else {
                // Invalid ACK in SYN_RECEIVED -> send RST with seq = seg.ack!
                self.emit_stateless_rst(
                    &seg.dst_ip,
                    &seg.src_ip,
                    seg.dst_port,
                    seg.src_port,
                    seg.ack,
                    0,
                    false,
                    sink,
                );
                return SegmentOutcome::Handled;
            }
        } else {
            // RFC 5961 §5.2 ACK validity check.
            let max_wnd = meta.max_snd_wnd.max(hot.snd_wnd).max(65_535);
            let ack_too_high = seq_gt(seg.ack, hot.snd_nxt);
            let ack_too_old = seq_lt(seg.ack, hot.snd_una.wrapping_sub(max_wnd));
            if ack_too_high || ack_too_old {
                self.maybe_send_challenge_ack(idx, &tuple, &hot, now_us, sink);
                return SegmentOutcome::Handled;
            }

            let eff_mss = self.effective_mss(&tuple, &warm, &opts);
            let prev_una = hot.snd_una;
            let acked_new = seq_gt(seg.ack, hot.snd_una);

            // Detect D-SACK (RFC 2883) before mutating scoreboard.
            let dsack_block = if seg.options.sack_count > 0 {
                SackScoreboard::detect_dsack(
                    seg.ack,
                    &seg.options.sack_blocks,
                    seg.options.sack_count as usize,
                )
            } else {
                None
            };
            let dsack_seen = dsack_block.is_some();
            if dsack_seen && let Some(v2) = &mut self.ecn_v2 {
                let mut ecn_row = EcnTelemetryV2Row::decode(v2.row_bytes(idx));
                ecn_row.dsack_dups = ecn_row.dsack_dups.saturating_add(1);
                ecn_row.encode(v2.row_bytes_mut(idx));
            }

            // Update RFC 6675 sender SACK scoreboard from incoming SACK blocks.
            let sacked_before = self.aux[idx].scoreboard.sacked_bytes();
            let mut new_sack_info = false;
            if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 && seg.options.sack_count > 0 {
                let start_idx = usize::from(dsack_seen);
                for &(l, r) in seg
                    .options
                    .sack_blocks
                    .iter()
                    .take(seg.options.sack_count as usize)
                    .skip(start_idx)
                {
                    if seq_gt(r, seg.ack) && seq_le(r, hot.snd_nxt) && seq_lt(l, r) {
                        let cl = if seq_lt(l, seg.ack) { seg.ack } else { l };
                        if self.aux[idx].scoreboard.insert_range(cl, r) {
                            new_sack_info = true;
                        }
                    }
                }
            }

            // RFC 7323 TSecr RTT measurement & Eifel spurious recovery detection.
            let mut rtt_measured_us: Option<u32> = None;
            if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0
                && let Some((_, tsecr)) = seg.options.timestamp
                && tsecr != 0
                && (acked_new || new_sack_info)
            {
                let ts_now = self.current_tsval(idx, &hot, now_us);
                let diff_ms = ts_now.wrapping_sub(tsecr);
                if diff_ms < 600_000 {
                    rtt_measured_us = Some(diff_ms.saturating_mul(1_000).max(1_000));
                }
                // Eifel spurious retransmission check (RFC 3522): TSecr predates recovery entry!
                if self.aux[idx].prior_cc.valid
                    && self.aux[idx].recovery_tsval != 0
                    && seq_lt(tsecr, self.aux[idx].recovery_tsval)
                    && acked_new
                {
                    congestion::undo_spurious_loss(
                        &mut hot,
                        &mut warm,
                        &mut self.aux[idx].prior_cc,
                    );
                    hot.flags &= !HOT_FLAG_IN_RECOVERY;
                    hot.ca_state = CaState::Open as u8;
                    // The "lost" segments were only late: reordering, as Linux learns it here.
                    warm.warm_flags |= WARM_FLAG_REORDERED;
                    self.record_loss_event(idx, LossEventKind::Undo, &hot, now_us);
                }
            }

            // D-SACK undo, like Linux once every retransmission of the episode came back as a
            // duplicate (`undo_retrans`).
            if dsack_seen && self.aux[idx].prior_cc.valid && self.aux[idx].undo_retrans > 0 {
                let aux = &mut self.aux[idx];
                aux.undo_retrans -= 1;
                if aux.undo_retrans == 0 {
                    congestion::undo_spurious_loss(&mut hot, &mut warm, &mut aux.prior_cc);
                    self.record_loss_event(idx, LossEventKind::Undo, &hot, now_us);
                }
            }

            // RFC 8985 RACK update.
            let rack_rtt = if self.config.enable_rack && (acked_new || new_sack_info) {
                let sack_slice = &seg.options.sack_blocks[..seg.options.sack_count as usize];
                self.aux[idx].sent.rack_update(
                    &mut warm, &hot, prev_una, seg.ack, sack_slice, dsack_seen, now_us,
                )
            } else {
                None
            };

            // RFC 8985 §6.2 step 5 on every ACK for outstanding data; segments still inside the
            // reorder window arm the reorder timer.
            let una = if acked_new { seg.ack } else { hot.snd_una };
            let rack_lost = if self.config.enable_rack
                && seq_lt(una, hot.snd_nxt)
                && (acked_new || new_sack_info || seg.ack == hot.snd_una)
            {
                let aux = &mut self.aux[idx];
                let (lost, wait) = aux
                    .sent
                    .rack_detect_loss(&warm, &aux.scoreboard, una, now_us);
                aux.rack_reo_deadline_us = wait.unwrap_or(0);
                if let Some(w) = wait {
                    self.arm_timer(idx, w);
                }
                lost
            } else {
                None
            };

            if let Some(rtt) = rtt_measured_us.or(rack_rtt) {
                self.update_rtt(idx, &mut hot, &mut warm, rtt);
            }

            // Reset keepalive / user timeout activity.
            timers.last_activity_us = now_us;
            opts.keepalive_probes_sent = 0;
            if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0
                && matches!(hot.tcp_state(), TcpState::Established | TcpState::CloseWait)
            {
                timers.keepalive_deadline_us =
                    now_us.saturating_add((opts.keepidle_secs as u64) * 1_000_000);
                self.arm_timer(idx, timers.keepalive_deadline_us);
            }

            // Window update (RFC 9293 §3.10.7.4).
            let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                tuple.snd_wscale
            } else {
                0
            };
            let new_snd_wnd = (seg.window as u32) << shift;
            let prev_snd_wnd = hot.snd_wnd;
            if seq_lt(hot.snd_wl1, seg.seq)
                || (hot.snd_wl1 == seg.seq
                    && (seq_lt(hot.snd_wl2, seg.ack)
                        || (hot.snd_wl2 == seg.ack && new_snd_wnd > hot.snd_wnd)))
            {
                hot.snd_wnd = new_snd_wnd;
                hot.snd_wl1 = seg.seq;
                hot.snd_wl2 = seg.ack;
                meta.max_snd_wnd = meta.max_snd_wnd.max(new_snd_wnd);
            }

            if hot.snd_wnd > 0 && (warm.warm_flags & WARM_FLAG_PERSIST_ACTIVE) != 0 {
                warm.warm_flags &= !WARM_FLAG_PERSIST_ACTIVE;
                timers.persist_deadline_us = 0;
                opts.persist_probes_sent = 0;
                wake_mask |= Readiness::OUT;
            }

            // ECN-Echo handling on sender: trigger CWR & halve cwnd once per RTT.
            if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 && (seg.flags & TCP_ECE) != 0 {
                if let Some(v2) = &mut self.ecn_v2 {
                    let mut ecn_row = EcnTelemetryV2Row::decode(v2.row_bytes(idx));
                    ecn_row.ece_acks_rx = ecn_row.ece_acks_rx.saturating_add(1);
                    ecn_row.encode(v2.row_bytes_mut(idx));
                }
                if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                    self.aux[idx].hystart = None;
                    congestion::on_loss(
                        CongestionAlgo::from_u8(tuple.cc_algo),
                        &mut hot,
                        &mut warm,
                        eff_mss,
                        now_us,
                        &mut self.aux[idx].prior_cc,
                    );
                    warm.recover_seq = hot.snd_nxt;
                    warm.warm_flags |= WARM_FLAG_ECN_CWR_NEEDED;
                    hot.ca_state = CaState::Cwr as u8;
                }
            }

            let mut need_fast_retransmit: Option<(u32, u32)> = None;

            if acked_new {
                self.aux[idx].last_ack_recv_us = now_us;
                let acked_total = seg.ack.wrapping_sub(hot.snd_una);
                hot.snd_una = seg.ack;
                self.aux[idx].scoreboard.delete_up_to(seg.ack);
                warm.rto_count = 0;
                warm.warm_flags &= !WARM_FLAG_TLP_IN_FLIGHT;
                self.aux[idx].sent.tlp_probe_seq = None;

                // Confirm PLPMTUD probe ONLY if the full probe segment was actually acknowledged!
                if self.config.enable_plpmtud
                    && warm.plpmtu_probe_size > 0
                    && let Some(probe_end) = self.aux[idx].plpmtu_probe_end_seq
                    && seq_ge(hot.snd_una, probe_end)
                {
                    self.aux[idx].plpmtu_probe_end_seq = None;
                    let ceil = if self.aux[idx].plpmtu_ceiling_mss > 0 {
                        self.aux[idx].plpmtu_ceiling_mss
                    } else {
                        tuple.local_mss.min(tuple.remote_mss)
                    };
                    let _ = rack::on_plpmtu_probe_acked(&mut warm, tuple.ip_version, ceil);
                }

                // Consume acknowledged payload bytes from tx_buf (excluding FIN seq if present).
                let tx_before = self.tx_bufs[idx].len();
                let fin_acked = (hot.flags & HOT_FLAG_FIN_SENT) != 0
                    && hot.snd_una == hot.snd_nxt
                    && (acked_total as usize) > tx_before;
                let data_acked = if fin_acked {
                    tx_before
                } else {
                    (acked_total as usize).min(tx_before)
                };
                if data_acked > 0 {
                    // Track bytes delivered per propagation RTT (`rack_min_rtt_us`) so send-buffer
                    // autotuning scales with real BDP without a queuing-delay feedback loop and
                    // without inflating on sub-millisecond local links whose receive window was
                    // opened by the 10 ms rcv-autotuning floor.
                    let min_rtt_us = if warm.rack_min_rtt_us > 0 {
                        u64::from(warm.rack_min_rtt_us)
                    } else {
                        u64::from(hot.srtt_us)
                    };
                    if min_rtt_us > 0 {
                        // Average delivery rate over at least 1 ms (or 1 RTT on WAN) so a single
                        // batched ACK delivery on a sub-millisecond local link cannot spike BDP.
                        let window_us = min_rtt_us.max(1_000);
                        let aux = &mut self.aux[idx];
                        if aux.bdp_window_start_us == 0 {
                            aux.bdp_window_start_us = now_us;
                            aux.bdp_window_bytes = data_acked as u32;
                        } else {
                            aux.bdp_window_bytes =
                                aux.bdp_window_bytes.saturating_add(data_acked as u32);
                            let elapsed = now_us.saturating_sub(aux.bdp_window_start_us);
                            if elapsed >= window_us {
                                let bdp = (u128::from(aux.bdp_window_bytes)
                                    * u128::from(min_rtt_us)
                                    / u128::from(elapsed))
                                .min(u128::from(u32::MAX))
                                    as u32;
                                aux.est_bdp = aux.est_bdp.max(bdp);
                                aux.bdp_window_bytes = 0;
                                aux.bdp_window_start_us = now_us;
                            }
                        }
                    }

                    // Linux tcp_sndbuf_expand: a writer the send buffer held back gets room for
                    // two effective BDPs (bounded by cwnd, max_snd_wnd, and measured BDP), up
                    // to `max_sndbuf`, unless it set SO_SNDBUF.
                    if self.tx_bufs[idx].available() < eff_mss as usize
                        && (opts.opt_flags & OPT_FLAG_SNDBUF_LOCK) == 0
                    {
                        let target = hot
                            .cwnd
                            .min(meta.max_snd_wnd)
                            .min(self.aux[idx].est_bdp)
                            .saturating_mul(2)
                            .min(self.config.max_sndbuf);
                        if target > meta.tx_cap {
                            meta.tx_cap = target;
                            self.tx_bufs[idx].set_capacity(target as usize);
                        }
                    }
                    self.tx_bufs[idx].consume(data_acked, &mut self.extent_pool);
                    meta.tx_len = self.tx_bufs[idx].len() as u32;
                    wake_mask |= Readiness::OUT;
                }

                // Check FIN ACK state transitions.
                if fin_acked {
                    match hot.tcp_state() {
                        TcpState::FinWait1 => {
                            hot.state = TcpState::FinWait2 as u8;
                            timers.rto_deadline_us = 0;
                            if (hot.flags & HOT_FLAG_USER_CLOSED) != 0 {
                                timers.timewait_deadline_us =
                                    now_us.saturating_add(self.config.timewait_us);
                                self.arm_timer(idx, timers.timewait_deadline_us);
                            }
                        }
                        TcpState::Closing => {
                            hot.state = TcpState::TimeWait as u8;
                            timers.rto_deadline_us = 0;
                            timers.timewait_deadline_us =
                                now_us.saturating_add(self.config.timewait_us);
                            self.arm_timer(idx, timers.timewait_deadline_us);
                        }
                        TcpState::LastAck => {
                            hot.state = TcpState::Closed as u8;
                            timers = TimersRow::default();
                            self.remove_from_flow_map(&tuple, h);
                        }
                        _ => {}
                    }
                }

                // Recovery exit or partial ACK handling!
                if (hot.flags & HOT_FLAG_IN_RECOVERY) != 0 {
                    if seq_ge(hot.snd_una, warm.recover_seq) {
                        // Full recovery complete!
                        hot.flags &= !HOT_FLAG_IN_RECOVERY;
                        hot.dup_acks = 0;
                        if hot.ca_state == CaState::Recovery as u8 {
                            hot.cwnd = hot.ssthresh;
                        }
                        hot.ca_state = CaState::Open as u8;
                        self.aux[idx].high_rxt = hot.snd_una;
                        self.record_loss_event(idx, LossEventKind::Exit, &hot, now_us);
                    } else {
                        // Partial ACK during recovery: the next lost hole above HighRxt (RFC 6675
                        // NextSeg rule 1), else what RACK found lost. Then, after an RTO, the next
                        // unSACKed segment above HighRxt (go-back-N); in fast recovery, snd_una
                        // once, so a lost tail does not wait for the RTO.
                        if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
                            let sb = &self.aux[idx].scoreboard;
                            let high_rxt = self.aux[idx].high_rxt;
                            let from = high_rxt.max_seq(hot.snd_una);
                            let loss = hot.ca_state == CaState::Loss as u8;
                            need_fast_retransmit = sb
                                .next_lost_hole(from, hot.snd_nxt, eff_mss)
                                .or(rack_lost)
                                .or_else(|| {
                                    if loss {
                                        sb.first_unsacked(from, hot.snd_nxt, eff_mss)
                                    } else if seq_ge(hot.snd_una, high_rxt) {
                                        sb.first_unsacked(hot.snd_una, hot.snd_nxt, eff_mss)
                                    } else {
                                        None
                                    }
                                });
                        } else {
                            let end = hot.snd_una.wrapping_add(eff_mss).min_seq(hot.snd_nxt);
                            if seq_lt(hot.snd_una, end) {
                                need_fast_retransmit = Some((hot.snd_una, end));
                            }
                        }
                    }
                } else {
                    hot.dup_acks = 0;
                    hot.ca_state = CaState::Open as u8;
                    if data_acked > 0 && hot.cwnd < meta.max_snd_wnd {
                        let mut in_css = false;
                        if self.config.hystart_min_rtt_thresh_us > 0 && hot.cwnd < hot.ssthresh {
                            let hs = self.aux[idx]
                                .hystart
                                .get_or_insert_with(|| Box::new(HyStartState::default()));
                            let probe_rtt = hs.sample_probe_rtt(hot.snd_una, now_us);
                            let hystart_rtt = rack_rtt.or(probe_rtt);
                            hs.on_ack_rtt(
                                &mut hot,
                                hystart_rtt,
                                self.config.hystart_min_rtt_thresh_us,
                            );
                            in_css = hs.in_css;
                            if hot.cwnd >= hot.ssthresh {
                                self.aux[idx].hystart = None;
                            }
                        } else if self.aux[idx].hystart.is_some() {
                            self.aux[idx].hystart = None;
                        }
                        congestion::on_ack(
                            CongestionAlgo::from_u8(tuple.cc_algo),
                            &mut hot,
                            &mut warm,
                            data_acked as u32,
                            eff_mss,
                            now_us,
                            in_css,
                        );
                    } else if data_acked > 0 && self.aux[idx].hystart.is_some() {
                        // Drop any queued HyStart++ probes while rwnd-limited so a later
                        // window expansion cannot feed a pause duration as a synthetic RTT
                        // or retain `Box<HyStartState>` across wraparound.
                        self.aux[idx].hystart = None;
                    }
                }

                // Update RTO & TLP timers.
                if hot.snd_una == hot.snd_nxt {
                    timers.rto_deadline_us = 0;
                    timers.tlp_deadline_us = 0;
                    timers.user_timeout_start_us = 0;
                    self.aux[idx].rack_reo_deadline_us = 0;
                } else {
                    timers.rto_deadline_us = now_us.saturating_add(hot.rto_us as u64);
                    if self.config.enable_tlp && !self.tlp_blocked(idx, &hot) {
                        let flight = hot.snd_nxt.wrapping_sub(hot.snd_una);
                        timers.tlp_deadline_us = SentSegTracker::compute_tlp_deadline(
                            &hot,
                            &warm,
                            flight,
                            eff_mss,
                            timers.rto_deadline_us,
                            now_us,
                        );
                    }
                    let tlp = Some(timers.tlp_deadline_us).filter(|&d| d > 0);
                    self.arm_timer(idx, tlp.unwrap_or(u64::MAX).min(timers.rto_deadline_us));
                }
            } else if seg.ack == hot.snd_una
                && seq_lt(hot.snd_una, hot.snd_nxt)
                && seg.payload.is_empty()
                && (seg.flags & TCP_FIN) == 0
                && new_snd_wnd == prev_snd_wnd
            {
                // Duplicate ACK!
                hot.dup_acks = hot.dup_acks.saturating_add(1);
                if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                    hot.ca_state = CaState::Disorder as u8;
                }

                // Check SACK loss / RACK loss / classic 3 dupACK trigger!
                let sack_lost = if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
                    let from = if (hot.flags & HOT_FLAG_IN_RECOVERY) != 0 {
                        self.aux[idx].high_rxt.max_seq(hot.snd_una)
                    } else {
                        hot.snd_una
                    };
                    self.aux[idx]
                        .scoreboard
                        .next_lost_hole(from, hot.snd_nxt, eff_mss)
                } else {
                    None
                };

                let trigger_loss = sack_lost.is_some() || rack_lost.is_some() || hot.dup_acks >= 3;
                if trigger_loss {
                    if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                        self.enter_fast_recovery(idx, &tuple, &mut hot, &mut warm, eff_mss, now_us);
                    }
                    let una_retransmitted = seq_gt(self.aux[idx].high_rxt, hot.snd_una);
                    need_fast_retransmit = sack_lost.or(rack_lost).or_else(|| {
                        if hot.dup_acks == 3 && !una_retransmitted {
                            let end = hot.snd_una.wrapping_add(eff_mss).min_seq(hot.snd_nxt);
                            if seq_lt(hot.snd_una, end) {
                                Some((hot.snd_una, end))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    });
                }
            }

            // RACK loss on an ACK neither path above handles (it advances in Open, or changes
            // the window or carries data, so it is not a duplicate ACK).
            if need_fast_retransmit.is_none()
                && let Some(lost) = rack_lost
            {
                if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                    self.enter_fast_recovery(idx, &tuple, &mut hot, &mut warm, eff_mss, now_us);
                }
                need_fast_retransmit = Some(lost);
            }

            // Perform SACK/RACK/NewReno fast retransmit immediately!
            if let Some(range) = need_fast_retransmit {
                self.retransmit_range(
                    idx, &tuple, &mut hot, &mut warm, &mut meta, range, eff_mss, now_us, sink,
                );
            }
            if hot.ca_state == CaState::Loss as u8 && acked_new {
                // RFC 5681 slow start after the RTO, go-back-N as fast as the window opens.
                let acked = seg.ack.wrapping_sub(prev_una);
                congestion::on_ack(
                    CongestionAlgo::from_u8(tuple.cc_algo),
                    &mut hot,
                    &mut warm,
                    acked,
                    eff_mss,
                    now_us,
                    false,
                );
                self.retransmit_go_back_n(
                    idx, &tuple, &mut hot, &mut warm, &mut meta, eff_mss, now_us, sink,
                );
            }
            if hot.ca_state == CaState::Recovery as u8 {
                let acked = if acked_new {
                    seg.ack.wrapping_sub(prev_una)
                } else {
                    0
                };
                self.reduce_cwnd(idx, &mut hot, acked, sacked_before, eff_mss);
            }
            if self.tlp_blocked(idx, &hot) {
                timers.tlp_deadline_us = 0;
            }
        }

        // Sync top-4 SACK scoreboard back to warm column if SACK active.
        if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
            let (sb4, sb_cnt) = self.aux[idx].scoreboard.export_top4();
            warm.snd_scoreboard = sb4;
            warm.snd_scoreboard_count = sb_cnt;
        }

        // --------------------------------------------------------------------
        // 6. Process Incoming Payload & FIN
        // --------------------------------------------------------------------
        let mut send_immediate_ack = false;
        let has_data = !seg.payload.is_empty();
        let has_fin = (seg.flags & TCP_FIN) != 0;

        if has_data || has_fin {
            // If user already closed the socket (`close()`), receiving new payload triggers RST!
            if has_data && (hot.flags & HOT_FLAG_USER_CLOSED) != 0 {
                self.emit_stateless_rst(
                    &tuple.local_addr(),
                    &tuple.remote_addr(),
                    tuple.local_port,
                    tuple.remote_port,
                    hot.snd_nxt,
                    0,
                    false,
                    sink,
                );
                self.abort_connection_locked(
                    h,
                    &tuple,
                    &mut hot,
                    &mut meta,
                    &mut timers,
                    net_errno::ECONNRESET.0,
                    actions,
                );
                return SegmentOutcome::Handled;
            }

            if has_data {
                self.aux[idx].last_data_recv_us = now_us;
            }

            // Trim segment to receive window `[rcv_nxt, rcv_nxt + rcv_wnd)`.
            let mut seg_seq = seg.seq;
            let mut seg_data = seg.payload;
            let mut seg_fin = has_fin;

            if seq_lt(seg_seq, hot.rcv_nxt) {
                let overlap = hot.rcv_nxt.wrapping_sub(seg_seq) as usize;
                if overlap >= seg_data.len() {
                    // Entire payload is duplicate -> record RFC 2883 D-SACK!
                    if !seg_data.is_empty() && (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
                        self.aux[idx]
                            .ooo
                            .record_dsack(seg_seq, seg_seq.wrapping_add(seg_data.len() as u32));
                    }
                    seg_data = &[];
                    seg_seq = hot.rcv_nxt;
                    if overlap > seg.payload.len() {
                        seg_fin = false;
                    }
                    send_immediate_ack = true;
                } else {
                    if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
                        self.aux[idx].ooo.record_dsack(seg_seq, hot.rcv_nxt);
                    }
                    seg_data = &seg_data[overlap..];
                    seg_seq = hot.rcv_nxt;
                }
            }

            // Clamp right edge to advertised receive window.
            let wnd_end = hot.rcv_nxt.wrapping_add(hot.rcv_wnd);
            if seq_ge(seg_seq, wnd_end) {
                seg_data = &[];
                if seg_seq != wnd_end {
                    seg_fin = false;
                }
                send_immediate_ack = true;
            } else {
                let max_accept = wnd_end.wrapping_sub(seg_seq) as usize;
                if seg_data.len() > max_accept {
                    seg_data = &seg_data[..max_accept];
                    seg_fin = false;
                }
            }

            if seg_seq == hot.rcv_nxt {
                // In-order delivery!
                let mut delivered_bytes = 0usize;
                let mut fin_delivered = false;

                if !seg_data.is_empty() {
                    if (hot.flags & HOT_FLAG_SHUT_RD) == 0 {
                        let written =
                            self.rx_bufs[idx].write_unchecked_cap(seg_data, &mut self.extent_pool);
                        self.mark_buf_active(idx);
                        delivered_bytes += written;
                    } else {
                        delivered_bytes += seg_data.len();
                    }
                    hot.rcv_nxt = hot.rcv_nxt.wrapping_add(seg_data.len() as u32);
                }

                if seg_fin {
                    hot.rcv_nxt = hot.rcv_nxt.wrapping_add(1);
                    fin_delivered = true;
                }

                // RFC 5681 §4.2: a segment that fills a gap is acknowledged at once.
                let filled_gap = !self.aux[idx].ooo.is_empty();
                if filled_gap {
                    send_immediate_ack = true;
                }
                // Drain any newly contiguous out-of-order segments!
                if !fin_delivered && filled_gap {
                    let ready = self.aux[idx].ooo.pop_contiguous(hot.rcv_nxt);
                    for ooo_seg in ready {
                        let ooo_end = ooo_seg.seq.wrapping_add(ooo_seg.data.len() as u32);
                        if seq_gt(ooo_end, hot.rcv_nxt) {
                            let skip = hot.rcv_nxt.wrapping_sub(ooo_seg.seq) as usize;
                            let slice = &ooo_seg.data[skip..];
                            if !slice.is_empty() {
                                if (hot.flags & HOT_FLAG_SHUT_RD) == 0 {
                                    self.rx_bufs[idx]
                                        .write_unchecked_cap(slice, &mut self.extent_pool);
                                    self.mark_buf_active(idx);
                                }
                                delivered_bytes += slice.len();
                                hot.rcv_nxt = hot.rcv_nxt.wrapping_add(slice.len() as u32);
                            }
                        }
                        if ooo_seg.has_fin {
                            hot.rcv_nxt = hot.rcv_nxt.wrapping_add(1);
                            fin_delivered = true;
                            break;
                        }
                    }
                }

                if delivered_bytes > 0 {
                    meta.rx_len = self.rx_bufs[idx].len() as u32;
                    wake_mask |= Readiness::IN;
                    if self.aux[idx].deferred_accept_waiting && tuple.listener_id != 0 {
                        self.aux[idx].deferred_accept_waiting = false;
                        outcome = SegmentOutcome::PassiveEstablished {
                            listener_id: tuple.listener_id,
                            child: h,
                        };
                    }
                    // Update receive window without ever shrinking advertised right edge!
                    self.recompute_rcv_wnd(idx, &mut hot, &mut meta);

                    // Delayed ACK vs immediate ACK logic:
                    // A GSO/GRO super-packet (or coalesced OOO delivery) carries multiple
                    // wire segments; count receive-MSS-sized segments so it ACKs immediately
                    // rather than stalling for the 40ms delayed-ACK timer.
                    let rcv_mss = {
                        let base = if tuple.local_mss > 0 {
                            tuple.local_mss as u32
                        } else {
                            self.calc_local_mss(tuple.ip_version, opts.maxseg_override) as u32
                        };
                        let opt_overhead: u32 = if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                            12
                        } else {
                            0
                        };
                        base.saturating_sub(opt_overhead).max(64) as usize
                    };
                    let segs_delivered =
                        delivered_bytes.div_ceil(rcv_mss).min(u8::MAX as usize) as u8;
                    opts.unacked_data_segs = opts.unacked_data_segs.saturating_add(segs_delivered);
                    let quickack = (opts.opt_flags & OPT_FLAG_QUICKACK) != 0;
                    if !self.config.enable_delayed_ack
                        || quickack
                        || opts.unacked_data_segs >= 2
                        || tuple.remote_addr().is_loopback()
                    {
                        send_immediate_ack = true;
                    } else {
                        hot.flags |= HOT_FLAG_NEED_ACK;
                        if timers.delack_deadline_us == 0 {
                            timers.delack_deadline_us = now_us.saturating_add(DEFAULT_DELACK_US);
                            self.arm_timer(idx, timers.delack_deadline_us);
                        }
                    }
                }

                if fin_delivered {
                    send_immediate_ack = true;
                    wake_mask |= Readiness::IN | Readiness::RDHUP;
                    match hot.tcp_state() {
                        TcpState::Established | TcpState::SynReceived => {
                            hot.state = TcpState::CloseWait as u8;
                        }
                        TcpState::FinWait1 => {
                            hot.state = TcpState::Closing as u8;
                        }
                        TcpState::FinWait2 => {
                            hot.state = TcpState::TimeWait as u8;
                            timers.timewait_deadline_us =
                                now_us.saturating_add(self.config.timewait_us);
                            timers.rto_deadline_us = 0;
                            self.arm_timer(idx, timers.timewait_deadline_us);
                        }
                        _ => {}
                    }
                }
            } else if !seg_data.is_empty() || seg_fin {
                // Out-of-order segment strictly above rcv_nxt -> buffer & send immediate SACK dupACK!
                self.aux[idx]
                    .ooo
                    .insert(hot.rcv_nxt, seg_seq, seg_data, seg_fin);
                send_immediate_ack = true;
            }

            // Sync receiver SACK blocks into warm column.
            let (rcv_sacks, rcv_cnt) = self.aux[idx].ooo.sack_blocks();
            warm.rcv_sack_blocks = rcv_sacks;
            warm.rcv_sack_count = rcv_cnt;
        }

        // --------------------------------------------------------------------
        // 7. Emit Pending TX Data / Queued FIN / Immediate ACK
        // --------------------------------------------------------------------
        let tx_emitted = self.emit_pending_for_conn(
            idx,
            &tuple,
            &mut hot,
            &mut warm,
            &mut meta,
            &mut timers,
            &mut opts,
            now_us,
            sink,
        );

        if send_immediate_ack && !tx_emitted {
            if batch_mode
                && !has_fin
                && self.aux[idx].ooo.is_empty()
                && (opts.opt_flags & OPT_FLAG_QUICKACK) == 0
            {
                // In bulk RX batch mode, coalesce clean in-order ACKs until batch end!
                hot.flags |= HOT_FLAG_NEED_ACK;
                self.mark_tx_pending(idx);
            } else {
                self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                opts.unacked_data_segs = 0;
            }
        } else if tx_emitted {
            opts.unacked_data_segs = 0;
            hot.flags &= !HOT_FLAG_NEED_ACK;
            timers.delack_deadline_us = 0;
        }

        // Persist modified columns (keeping untouched columns clean for snapshot minimal dirty pages!).
        hot.encode(self.hot.row_bytes_mut(idx));
        if warm != orig_warm {
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
        }
        if meta != orig_meta {
            meta.encode(self.buf_meta.row_bytes_mut(idx));
        }
        if timers != orig_timers {
            timers.encode(self.timers.row_bytes_mut(idx));
        }
        if opts != orig_opts {
            opts.encode(self.opts.row_bytes_mut(idx));
        }

        if !wake_mask.is_empty() {
            actions.push_wake(h.wait_token(), wake_mask);
        }

        // If an orphaned (already-closed) socket completed its final transition to `Closed`
        // (e.g. `LastAck` receiving the peer's final ACK), reclaim its slot immediately.
        if hot.tcp_state() == TcpState::Closed && (hot.flags & HOT_FLAG_USER_CLOSED) != 0 {
            self.free_slot(h);
        }

        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn on_segment_syn_sent(
        &mut self,
        h: ConnHandle,
        tuple: &mut ConnTupleRow,
        hot: &mut TcpHotRow,
        seg: &ParsedTcpSegment<'_>,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> SegmentOutcome {
        let idx = h.index as usize;
        let has_ack = (seg.flags & TCP_ACK) != 0;
        let has_rst = (seg.flags & TCP_RST) != 0;
        let has_syn = (seg.flags & TCP_SYN) != 0;

        if has_ack && (seq_le(seg.ack, tuple.iss) || seq_gt(seg.ack, hot.snd_nxt)) {
            if !has_rst {
                self.emit_stateless_rst(
                    &seg.dst_ip,
                    &seg.src_ip,
                    seg.dst_port,
                    seg.src_port,
                    seg.ack,
                    0,
                    false,
                    sink,
                );
            }
            return SegmentOutcome::Handled;
        }

        if has_rst {
            if has_ack {
                let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
                let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
                self.abort_connection_locked(
                    h,
                    tuple,
                    hot,
                    &mut meta,
                    &mut timers,
                    net_errno::ECONNREFUSED.0,
                    actions,
                );
            }
            return SegmentOutcome::Handled;
        }

        if !has_syn {
            return SegmentOutcome::Handled;
        }

        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));

        // Negotiate SYN options.
        let peer_mss = seg.options.mss.unwrap_or(536).max(88);
        tuple.remote_mss = peer_mss;
        if !seg.options.sack_permitted {
            tuple.flags &= !TUPLE_FLAG_SACK_PERM;
        }
        if seg.options.timestamp.is_none() {
            tuple.flags &= !TUPLE_FLAG_TS_ENABLED;
        } else if let Some((tsval, _)) = seg.options.timestamp {
            hot.ts_recent = tsval;
            self.aux[idx].last_ts_update_us = now_us;
        }
        if let Some(ws) = seg.options.window_scale {
            if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                tuple.snd_wscale = ws.min(14);
            }
        } else {
            tuple.flags &= !TUPLE_FLAG_WSCALE_ENABLED;
            tuple.snd_wscale = 0;
            tuple.rcv_wscale = 0;
        }
        if (seg.flags & TCP_ECE) == 0 {
            tuple.flags &= !TUPLE_FLAG_ECN_NEGOTIATED;
        }
        tuple.encode(self.tuples.row_bytes_mut(idx));

        hot.rcv_nxt = seg.seq.wrapping_add(1);
        hot.last_ack_sent = hot.rcv_nxt;
        // RFC 7323 §2.2: SYN / SYN-ACK window is NEVER scaled!
        hot.snd_wnd = seg.window as u32;
        hot.snd_wl1 = seg.seq;
        hot.snd_wl2 = seg.ack;
        meta.max_snd_wnd = hot.snd_wnd;
        meta.rcv_max_adv_edge = hot.rcv_nxt.wrapping_add(hot.rcv_wnd);

        let eff_mss = self.effective_mss(tuple, &warm, &opts);
        hot.cwnd = INITIAL_CWND_SEGS.saturating_mul(eff_mss);
        self.aux[idx].scoreboard = SackScoreboard::new(eff_mss);

        if has_ack {
            // Standard active open: SYN_SENT + SYN|ACK -> ESTABLISHED!
            hot.snd_una = seg.ack;
            hot.state = TcpState::Established as u8;
            timers.rto_deadline_us = 0;
            warm.rto_count = 0;
            if timers.last_activity_us > 0 && now_us > timers.last_activity_us {
                let rtt_us = (now_us - timers.last_activity_us).min(u32::MAX as u64) as u32;
                self.update_rtt(idx, hot, &mut warm, rtt_us);
            } else {
                hot.rto_us = self.config.min_rto_us;
            }
            if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0 {
                timers.keepalive_deadline_us =
                    now_us.saturating_add((opts.keepidle_secs as u64) * 1_000_000);
                self.arm_timer(idx, timers.keepalive_deadline_us);
            }
            self.emit_ack(idx, tuple, hot, &mut meta, &mut timers, now_us, sink);
            actions.push_wake(h.wait_token(), Readiness::OUT);
        } else {
            // Simultaneous open / self-connect: SYN_SENT + bare SYN -> SYN_RECEIVED!
            hot.state = TcpState::SynReceived as u8;
            timers.rto_deadline_us = now_us.saturating_add(DEFAULT_INITIAL_RTO_US as u64);
            self.arm_timer(idx, timers.rto_deadline_us);
            self.emit_syn(idx, tuple, hot, now_us, true, sink);
        }

        hot.encode(self.hot.row_bytes_mut(idx));
        warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        timers.encode(self.timers.row_bytes_mut(idx));
        SegmentOutcome::Handled
    }

    fn on_segment_time_wait(
        &mut self,
        h: ConnHandle,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        seg: &ParsedTcpSegment<'_>,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> SegmentOutcome {
        let idx = h.index as usize;
        // RFC 1337 TIME_WAIT assassination protection: ignore RST in TIME_WAIT!
        if (seg.flags & TCP_RST) != 0 {
            if self.config.ignore_rst_in_timewait {
                return SegmentOutcome::Handled;
            }
            self.free_slot(h);
            return SegmentOutcome::Handled;
        }

        // RFC 1122 / Linux TIME_WAIT reuse on new SYN with higher sequence or newer timestamp!
        if (seg.flags & TCP_SYN) != 0 && (seg.flags & TCP_ACK) == 0 && self.config.timewait_reuse {
            let ts_ok = if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                seg.options
                    .timestamp
                    .map(|(tsval, _)| seq_gt(tsval, hot.ts_recent) || tsval == hot.ts_recent)
                    .unwrap_or(false)
            } else {
                false
            };
            if seq_gt(seg.seq, hot.rcv_nxt) || ts_ok {
                self.free_slot(h);
                return SegmentOutcome::TimeWaitReused;
            }
        }

        // Duplicate FIN in TIME_WAIT extends 2MSL timer and re-sends ACK!
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        if (seg.flags & TCP_FIN) != 0 {
            timers.timewait_deadline_us = now_us.saturating_add(self.config.timewait_us);
            timers.encode(self.timers.row_bytes_mut(idx));
            self.arm_timer(idx, timers.timewait_deadline_us);
        }
        self.emit_ack(idx, tuple, hot, &mut meta, &mut timers, now_us, sink);
        hot.encode(self.hot.row_bytes_mut(idx));
        SegmentOutcome::Handled
    }

    // ========================================================================
    // Application Socket Operations (Send, Recv, Shutdown, Close, Readiness)
    // ========================================================================

    /// Enqueue application data into the 4 KiB CoW extent-backed TX buffer and emit
    /// segments immediately where `cwnd`, `snd_wnd`, Nagle, and `TCP_CORK` permit.
    pub fn send(
        &mut self,
        h: ConnHandle,
        data: &[u8],
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));

        if meta.last_error != 0 {
            let err = meta.last_error;
            meta.last_error = 0;
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            return Err(Errno(err));
        }
        if (hot.flags & HOT_FLAG_SHUT_WR) != 0 {
            return Err(EPIPE);
        }
        match hot.tcp_state() {
            TcpState::Established | TcpState::CloseWait => {}
            TcpState::SynSent | TcpState::SynReceived => return Err(Errno::EAGAIN),
            TcpState::Closed => return Err(EPIPE),
            _ => return Err(EPIPE),
        }

        if data.is_empty() {
            return Ok(0);
        }
        let written = self.tx_bufs[idx].write(data, &mut self.extent_pool);
        if written == 0 {
            return Err(Errno::EAGAIN);
        }
        self.mark_buf_active(idx);
        meta.tx_len = self.tx_bufs[idx].len() as u32;

        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let orig_warm = warm;
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let orig_timers = timers;
        let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let orig_opts = opts;

        if (opts.opt_flags & OPT_FLAG_CORK) != 0 && self.aux[idx].cork_since_us == 0 {
            let start = now_us.max(1);
            self.aux[idx].cork_since_us = start;
            self.arm_timer(idx, start.saturating_add(DEFAULT_CORK_TIMEOUT_US));
        }

        self.emit_pending_for_conn(
            idx,
            &tuple,
            &mut hot,
            &mut warm,
            &mut meta,
            &mut timers,
            &mut opts,
            now_us,
            sink,
        );

        hot.encode(self.hot.row_bytes_mut(idx));
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        if warm != orig_warm {
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
        }
        if timers != orig_timers {
            timers.encode(self.timers.row_bytes_mut(idx));
        }
        if opts != orig_opts {
            opts.encode(self.opts.row_bytes_mut(idx));
        }
        Ok(written)
    }

    /// Read received bytes from the 4 KiB CoW extent-backed RX buffer, updating the
    /// advertised receive window and emitting a window update ACK if needed.
    pub fn recv(
        &mut self,
        h: ConnHandle,
        dst: &mut [u8],
        peek: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));

        // Linux: buffered unread data is readable even after reset or close until drained!
        if !self.rx_bufs[idx].is_empty() {
            let n = if peek {
                self.rx_bufs[idx].peek_at_into(0, dst)
            } else {
                self.rx_bufs[idx].read(dst, &mut self.extent_pool)
            };
            if !peek && n > 0 {
                meta.rx_len = self.rx_bufs[idx].len() as u32;
                let prev_wnd = hot.rcv_wnd;

                // Receive buffer auto-tuning (Linux tcp_rcv_space_adjust).
                let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
                if self.config.enable_rcv_autotuning && (opts.opt_flags & OPT_FLAG_RCVBUF_LOCK) == 0
                {
                    let rtt = hot.srtt_us.max(10_000);
                    opts.rcv_auto_bytes = opts.rcv_auto_bytes.saturating_add(n as u32);
                    let now32 = now_us as u32;
                    if opts.rcv_auto_start_us == 0 {
                        opts.rcv_auto_start_us = now32;
                    } else if now32.wrapping_sub(opts.rcv_auto_start_us) >= rtt {
                        let copied = opts.rcv_auto_bytes;
                        let target = copied
                            .saturating_mul(2)
                            .clamp(self.config.default_rcvbuf, self.config.max_rcvbuf);
                        if target > meta.rx_cap {
                            meta.rx_cap = target;
                            meta.rcv_auto_target = target;
                            self.rx_bufs[idx].set_capacity(target as usize);
                        }
                        opts.rcv_auto_bytes = 0;
                        opts.rcv_auto_start_us = now32;
                    }
                    opts.encode(self.opts.row_bytes_mut(idx));
                }

                self.recompute_rcv_wnd(idx, &mut hot, &mut meta);
                let eff_mss = self.effective_mss(
                    &tuple,
                    &SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx)),
                    &TcpOptsRow::decode(self.opts.row_bytes(idx)),
                );

                // Emit window update ACK when reopening from zero/small window or >= 50% capacity!
                // Growth is measured on the window as advertised (scaled, clamped to the field), so
                // a clamped window never repeats an identical ACK that the peer counts as a dupack.
                let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                    tuple.rcv_wscale
                } else {
                    0
                };
                let adv = |w: u32| (w >> shift).min(u16::MAX as u32) << shift;
                let wnd_growth = adv(hot.rcv_wnd).saturating_sub(adv(prev_wnd));
                if matches!(
                    hot.tcp_state(),
                    TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2
                ) && wnd_growth > 0
                    && ((prev_wnd < eff_mss && hot.rcv_wnd >= eff_mss)
                        || wnd_growth >= (meta.rx_cap / 2).max(eff_mss.saturating_mul(2)))
                {
                    let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
                    self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                    timers.encode(self.timers.row_bytes_mut(idx));
                }

                hot.encode(self.hot.row_bytes_mut(idx));
                meta.encode(self.buf_meta.row_bytes_mut(idx));
            }
            return Ok(n);
        }

        if meta.last_error != 0 {
            let err = meta.last_error;
            meta.last_error = 0;
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            return Err(Errno(err));
        }

        if (hot.flags & HOT_FLAG_SHUT_RD) != 0 {
            return Ok(0);
        }

        match hot.tcp_state() {
            TcpState::CloseWait
            | TcpState::Closing
            | TcpState::LastAck
            | TcpState::TimeWait
            | TcpState::Closed => Ok(0),
            TcpState::Established
            | TcpState::FinWait1
            | TcpState::FinWait2
            | TcpState::SynSent
            | TcpState::SynReceived => Err(Errno::EAGAIN),
            TcpState::Listen => Err(net_errno::ENOTCONN),
        }
    }

    /// Half-close read and/or write directions (`SHUT_RD`, `SHUT_WR`, `SHUT_RDWR`).
    pub fn shutdown(
        &mut self,
        h: ConnHandle,
        shut_rd: bool,
        shut_wr: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> Result<(), Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));

        let state = hot.tcp_state();
        if state == TcpState::Closed {
            return Err(net_errno::ENOTCONN);
        }

        let mut wake = Readiness::EMPTY;
        if state == TcpState::SynSent && (shut_rd || shut_wr) {
            if shut_rd {
                hot.flags |= HOT_FLAG_SHUT_RD;
            }
            if shut_wr {
                hot.flags |= HOT_FLAG_SHUT_WR | HOT_FLAG_FIN_QUEUED;
            }
            hot.state = TcpState::Closed as u8;
            if meta.last_error == 0 {
                meta.last_error = net_errno::ECONNRESET.0;
            }
            timers = TimersRow::default();
            self.remove_from_flow_map(&tuple, h);
            wake |=
                Readiness::HUP | Readiness::ERR | Readiness::IN | Readiness::OUT | Readiness::RDHUP;
            hot.encode(self.hot.row_bytes_mut(idx));
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            timers.encode(self.timers.row_bytes_mut(idx));
            opts.encode(self.opts.row_bytes_mut(idx));
            actions.push_wake(h.wait_token(), wake);
            return Ok(());
        }
        if shut_rd {
            hot.flags |= HOT_FLAG_SHUT_RD;
            wake |= Readiness::IN | Readiness::RDHUP;
        }
        if shut_wr && (hot.flags & HOT_FLAG_SHUT_WR) == 0 {
            hot.flags |= HOT_FLAG_SHUT_WR | HOT_FLAG_FIN_QUEUED;
            wake |= Readiness::OUT;
            match state {
                TcpState::Established | TcpState::SynReceived => {
                    // Emit pending TX data + FIN as cwnd/snd_wnd permit!
                    self.emit_pending_for_conn(
                        idx,
                        &tuple,
                        &mut hot,
                        &mut warm,
                        &mut meta,
                        &mut timers,
                        &mut opts,
                        now_us,
                        sink,
                    );
                }
                TcpState::CloseWait => {
                    self.emit_pending_for_conn(
                        idx,
                        &tuple,
                        &mut hot,
                        &mut warm,
                        &mut meta,
                        &mut timers,
                        &mut opts,
                        now_us,
                        sink,
                    );
                }
                _ => {}
            }
        }

        hot.encode(self.hot.row_bytes_mut(idx));
        warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        timers.encode(self.timers.row_bytes_mut(idx));
        opts.encode(self.opts.row_bytes_mut(idx));
        if !wake.is_empty() {
            actions.push_wake(h.wait_token(), wake);
        }
        Ok(())
    }

    /// Close a TCP connection (honoring `SO_LINGER` and Linux RST-on-unread-data semantics).
    pub fn close(
        &mut self,
        h: ConnHandle,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> Result<(), Errno> {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let state = hot.tcp_state();

        let linger_zero = (opts.opt_flags & OPT_FLAG_LINGER_ON) != 0 && opts.linger_secs == 0;
        let has_unread = !self.rx_bufs[idx].is_empty();

        // Linux & gVisor semantics:
        // - SO_LINGER(on, 0) sends RST immediately and aborts.
        // - Closing an active socket with unread RX data sends RST (TestRstOnCloseWithUnreadData).
        if (linger_zero || has_unread)
            && matches!(
                state,
                TcpState::SynReceived
                    | TcpState::Established
                    | TcpState::FinWait1
                    | TcpState::FinWait2
                    | TcpState::CloseWait
            )
        {
            self.emit_stateless_rst(
                &tuple.local_addr(),
                &tuple.remote_addr(),
                tuple.local_port,
                tuple.remote_port,
                hot.snd_nxt,
                hot.rcv_nxt,
                true,
                sink,
            );
            self.free_slot(h);
            actions.push_wake(h.wait_token(), Readiness::HUP);
            return Ok(());
        }

        if state == TcpState::Closed || state == TcpState::SynSent {
            self.free_slot(h);
            return Ok(());
        }

        hot.flags |= HOT_FLAG_USER_CLOSED;
        hot.encode(self.hot.row_bytes_mut(idx));
        self.shutdown(h, true, true, now_us, sink, actions)?;
        // An orphaned socket already in `FIN_WAIT2` (e.g. after `shutdown(SHUT_WR)` followed by
        // `close()`) arms the `tcp_fin_timeout` orphan timer so its slot and port cannot leak
        // forever if the peer never sends FIN or RST.
        if state == TcpState::FinWait2 && self.is_handle_live(h) {
            let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
            if timers.timewait_deadline_us == 0 {
                timers.timewait_deadline_us = now_us.saturating_add(self.config.timewait_us);
                timers.encode(self.timers.row_bytes_mut(idx));
                self.arm_timer(idx, timers.timewait_deadline_us);
            }
        }
        Ok(())
    }

    /// Immediately abort a connection (e.g. a `SYN_RCVD` child on listener shutdown) by sending
    /// RST and freeing the slot.
    pub fn abort_with_rst(
        &mut self,
        h: ConnHandle,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) {
        self.observe_clock(now_us);
        if !self.is_handle_live(h) {
            return;
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        if matches!(
            hot.tcp_state(),
            TcpState::SynReceived
                | TcpState::Established
                | TcpState::FinWait1
                | TcpState::FinWait2
                | TcpState::CloseWait
        ) {
            self.emit_stateless_rst(
                &tuple.local_addr(),
                &tuple.remote_addr(),
                tuple.local_port,
                tuple.remote_port,
                hot.snd_nxt,
                hot.rcv_nxt,
                true,
                sink,
            );
        }
        self.free_slot(h);
        actions.push_wake(h.wait_token(), Readiness::HUP);
    }

    /// Compute Linux `POLL*` readiness bitmask for `poll` / `epoll` without side effects.
    pub fn poll_readiness(&self, h: ConnHandle) -> Readiness {
        if !self.is_handle_live(h) {
            return Readiness::NVAL;
        }
        let idx = h.index as usize;
        let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut mask = Readiness::EMPTY;

        if meta.last_error != 0 {
            mask |= Readiness::ERR | Readiness::IN | Readiness::OUT;
        }

        match hot.tcp_state() {
            TcpState::Closed => {
                mask |= Readiness::IN | Readiness::OUT | Readiness::RDHUP | Readiness::HUP;
            }
            TcpState::SynSent | TcpState::SynReceived => {}
            TcpState::Established => {
                if !self.rx_bufs[idx].is_empty() || (hot.flags & HOT_FLAG_SHUT_RD) != 0 {
                    mask |= Readiness::IN;
                }
                if self.tx_bufs[idx].available() > 0 && (hot.flags & HOT_FLAG_SHUT_WR) == 0 {
                    mask |= Readiness::OUT;
                }
            }
            TcpState::FinWait1 | TcpState::FinWait2 => {
                if !self.rx_bufs[idx].is_empty() || (hot.flags & HOT_FLAG_SHUT_RD) != 0 {
                    mask |= Readiness::IN;
                }
            }
            TcpState::CloseWait => {
                mask |= Readiness::IN | Readiness::RDHUP;
                if self.tx_bufs[idx].available() > 0 && (hot.flags & HOT_FLAG_SHUT_WR) == 0 {
                    mask |= Readiness::OUT;
                }
            }
            TcpState::Closing | TcpState::LastAck | TcpState::TimeWait => {
                mask |= Readiness::IN | Readiness::RDHUP | Readiness::HUP;
            }
            TcpState::Listen => {}
        }

        mask
    }

    /// Populate Linux `struct tcp_info` (104 B) from columnar rows.
    pub fn tcp_info(&self, h: ConnHandle, now_us: u64) -> Option<TcpInfo> {
        if !self.is_handle_live(h) {
            return None;
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        let eff_mss = self.effective_mss(&tuple, &warm, &opts);

        let mut tcpi_options = 0u8;
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            tcpi_options |= 1;
        }
        if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
            tcpi_options |= 2;
        }
        if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tcpi_options |= 4;
        }
        if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 {
            tcpi_options |= 8;
        }

        let (rtt_us, rttvar_us, rto_us) = if self.v3_activated
            && let Some(v3) = &self.rtt_ns_v3
        {
            let r3 = RttNsV3Row::decode(v3.row_bytes(idx));
            (
                (r3.srtt_ns / 1000) as u32,
                (r3.rttvar_ns / 1000) as u32,
                (r3.rto_ns / 1000) as u32,
            )
        } else {
            (hot.srtt_us, hot.rttvar_us, hot.rto_us)
        };

        let unacked_bytes = hot.snd_nxt.wrapping_sub(hot.snd_una);
        let aux = &self.aux[idx];
        Some(TcpInfo {
            tcpi_state: hot.tcp_state().to_linux_state(),
            tcpi_ca_state: hot.ca_state,
            tcpi_retransmits: warm.rto_count,
            tcpi_probes: opts
                .persist_probes_sent
                .saturating_add(opts.keepalive_probes_sent),
            tcpi_backoff: warm.rto_count,
            tcpi_options,
            tcpi_wscale: (tuple.snd_wscale & 0x0f) | ((tuple.rcv_wscale & 0x0f) << 4),
            tcpi_delivery_rate_app_limited: u8::from((hot.flags & HOT_FLAG_APP_LIMITED) != 0),
            tcpi_rto: rto_us,
            tcpi_ato: DEFAULT_DELACK_US as u32,
            tcpi_snd_mss: eff_mss,
            tcpi_rcv_mss: tuple.local_mss as u32,
            tcpi_unacked: unacked_bytes.div_ceil(eff_mss.max(1)),
            tcpi_sacked: aux.scoreboard.sacked_bytes().div_ceil(eff_mss.max(1)),
            tcpi_lost: 0,
            tcpi_retrans: aux.retransmits_total,
            tcpi_fackets: 0,
            tcpi_last_data_sent: (now_us.saturating_sub(aux.last_data_sent_us) / 1000) as u32,
            tcpi_last_ack_sent: (now_us.saturating_sub(aux.last_ack_sent_us) / 1000) as u32,
            tcpi_last_data_recv: (now_us.saturating_sub(aux.last_data_recv_us) / 1000) as u32,
            tcpi_last_ack_recv: (now_us.saturating_sub(aux.last_ack_recv_us) / 1000) as u32,
            tcpi_pmtu: warm.pmtu,
            tcpi_rcv_ssthresh: hot.rcv_wnd,
            tcpi_rtt: rtt_us,
            tcpi_rttvar: rttvar_us,
            tcpi_snd_ssthresh: hot.ssthresh / eff_mss.max(1),
            tcpi_snd_cwnd: hot.cwnd / eff_mss.max(1),
            tcpi_advmss: tuple.local_mss as u32,
            tcpi_reordering: 3,
            tcpi_rcv_rtt: rtt_us,
            tcpi_rcv_space: self.rx_bufs[idx].capacity() as u32,
            tcpi_total_retrans: aux.retransmits_total,
        })
    }

    // ========================================================================
    // Pending TX Flush & Timer Poll
    // ========================================================================

    /// Flush all queued TX segments and coalesced batch ACKs in this shard.
    pub fn flush_pending_tx(&mut self, now_us: u64, sink: &mut impl TxFrameSink) -> usize {
        self.observe_clock(now_us);
        let mut emitted = 0usize;
        let pending = core::mem::take(&mut self.tx_pending);
        for slot in pending {
            let idx = slot as usize;
            self.tx_queued[idx] = false;
            if (self.read_generation(idx) & 1) == 0 {
                continue;
            }
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            if hot.tcp_state() == TcpState::Closed {
                continue;
            }
            let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            let orig_warm = warm;
            let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
            let orig_meta = meta;
            let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
            let orig_timers = timers;
            let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
            let orig_opts = opts;

            if self.emit_pending_for_conn(
                idx,
                &tuple,
                &mut hot,
                &mut warm,
                &mut meta,
                &mut timers,
                &mut opts,
                now_us,
                sink,
            ) {
                emitted += 1;
                hot.flags &= !HOT_FLAG_NEED_ACK;
                timers.delack_deadline_us = 0;
                opts.unacked_data_segs = 0;
            } else if (hot.flags & HOT_FLAG_NEED_ACK) != 0 {
                self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
                hot.flags &= !HOT_FLAG_NEED_ACK;
                timers.delack_deadline_us = 0;
                opts.unacked_data_segs = 0;
                emitted += 1;
            }

            hot.encode(self.hot.row_bytes_mut(idx));
            if warm != orig_warm {
                warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            }
            if meta != orig_meta {
                meta.encode(self.buf_meta.row_bytes_mut(idx));
            }
            if timers != orig_timers {
                timers.encode(self.timers.row_bytes_mut(idx));
            }
            if opts != orig_opts {
                opts.encode(self.opts.row_bytes_mut(idx));
            }
        }
        emitted
    }

    /// Poll all armed timers (RTO, Delayed ACK, Persist/Zero-Window, TLP, Keepalive,
    /// `TCP_USER_TIMEOUT`, `TCP_CORK`, `TIME_WAIT`) at `now_us`.
    pub fn poll_timers(
        &mut self,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> usize {
        self.observe_clock(now_us);
        let mut fired = 0usize;
        let candidates = core::mem::take(&mut self.timer_active);
        for slot in candidates {
            let idx = slot as usize;
            self.timer_tracked[idx] = false;
            let slot_gen = self.read_generation(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let h = ConnHandle::new(self.shard_id, slot, slot_gen);
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let state = hot.tcp_state();
            if state == TcpState::Closed {
                continue;
            }
            let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
            let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
            let mut opts = TcpOptsRow::decode(self.opts.row_bytes(idx));

            // 1. TIME_WAIT 2MSL / orphaned FIN_WAIT2 expiry.
            let is_orphan_fin_wait2 =
                state == TcpState::FinWait2 && (hot.flags & HOT_FLAG_USER_CLOSED) != 0;
            if (state == TcpState::TimeWait || is_orphan_fin_wait2)
                && timers.timewait_deadline_us > 0
                && now_us >= timers.timewait_deadline_us
            {
                fired += 1;
                self.free_slot(h);
                continue;
            }

            // 2. TCP_USER_TIMEOUT check.
            if opts.user_timeout_ms > 0
                && timers.user_timeout_start_us > 0
                && now_us.saturating_sub(timers.user_timeout_start_us)
                    >= (opts.user_timeout_ms as u64) * 1_000
            {
                fired += 1;
                self.abort_connection_locked(
                    h,
                    &tuple,
                    &mut hot,
                    &mut meta,
                    &mut timers,
                    ETIMEDOUT.0,
                    actions,
                );
                continue;
            }

            // 3. Delayed ACK timer.
            if timers.delack_deadline_us > 0 && now_us >= timers.delack_deadline_us {
                fired += 1;
                timers.delack_deadline_us = 0;
                hot.flags &= !HOT_FLAG_NEED_ACK;
                opts.unacked_data_segs = 0;
                self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
            }

            // 4. TCP_CORK 200ms flush.
            if (opts.opt_flags & OPT_FLAG_CORK) != 0
                && self.aux[idx].cork_since_us > 0
                && now_us.saturating_sub(self.aux[idx].cork_since_us) >= DEFAULT_CORK_TIMEOUT_US
            {
                self.aux[idx].cork_since_us = 0;
                let saved = opts.opt_flags;
                opts.opt_flags &= !OPT_FLAG_CORK;
                self.emit_pending_for_conn(
                    idx,
                    &tuple,
                    &mut hot,
                    &mut warm,
                    &mut meta,
                    &mut timers,
                    &mut opts,
                    now_us,
                    sink,
                );
                opts.opt_flags = saved;
            }

            // 5a. RACK reorder timer (RFC 8985 §6.3): segments that were still inside the
            // reorder window on the last ACK.
            let reo_deadline = self.aux[idx].rack_reo_deadline_us;
            if reo_deadline > 0 && now_us >= reo_deadline {
                fired += 1;
                let aux = &mut self.aux[idx];
                let (lost, wait) =
                    aux.sent
                        .rack_detect_loss(&warm, &aux.scoreboard, hot.snd_una, now_us);
                aux.rack_reo_deadline_us = wait.unwrap_or(0);
                if let Some(range) = lost
                    && matches!(
                        state,
                        TcpState::Established
                            | TcpState::CloseWait
                            | TcpState::FinWait1
                            | TcpState::Closing
                            | TcpState::LastAck
                    )
                {
                    let eff_mss = self.effective_mss(&tuple, &warm, &opts);
                    if (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                        self.enter_fast_recovery(idx, &tuple, &mut hot, &mut warm, eff_mss, now_us);
                    }
                    self.retransmit_range(
                        idx, &tuple, &mut hot, &mut warm, &mut meta, range, eff_mss, now_us, sink,
                    );
                }
            }

            if self.tlp_blocked(idx, &hot) {
                timers.tlp_deadline_us = 0;
            }

            // 5b. Tail Loss Probe (TLP, RFC 8985 §7.3).
            if self.config.enable_tlp
                && timers.tlp_deadline_us > 0
                && now_us >= timers.tlp_deadline_us
                && seq_lt(hot.snd_una, hot.snd_nxt)
                && matches!(
                    state,
                    TcpState::Established | TcpState::CloseWait | TcpState::FinWait1
                )
            {
                fired += 1;
                timers.tlp_deadline_us = 0;
                let eff_mss = self.effective_mss(&tuple, &warm, &opts);
                let in_flight = hot.snd_nxt.wrapping_sub(hot.snd_una) as usize;
                let unsent = self.tx_bufs[idx].len().saturating_sub(in_flight);
                if unsent > 0 && (in_flight as u32) < hot.snd_wnd {
                    // RFC 8985 §7.3: send 1 new segment if available and rwnd allows!
                    let send_len = unsent
                        .min(eff_mss as usize)
                        .min(hot.snd_wnd.saturating_sub(in_flight as u32) as usize);
                    if send_len > 0 {
                        let seq = hot.snd_nxt;
                        hot.snd_nxt = hot.snd_nxt.wrapping_add(send_len as u32);
                        self.emit_data_segment(
                            idx, &tuple, &mut hot, &mut warm, &mut meta, seq, in_flight, send_len,
                            eff_mss, false, now_us, false, sink,
                        );
                        warm.warm_flags |= WARM_FLAG_TLP_IN_FLIGHT;
                        self.aux[idx].sent.tlp_probe_seq = Some(seq);
                    }
                } else if let Some((ps, pe)) =
                    self.aux[idx]
                        .sent
                        .last_unacked_range(hot.snd_una, hot.snd_nxt, eff_mss)
                {
                    let len = pe.wrapping_sub(ps) as usize;
                    let off = ps.wrapping_sub(hot.snd_una) as usize;
                    if len > 0 && off + len <= self.tx_bufs[idx].len() {
                        self.emit_data_segment(
                            idx, &tuple, &mut hot, &mut warm, &mut meta, ps, off, len, eff_mss,
                            false, now_us, true, sink,
                        );
                        warm.warm_flags |= WARM_FLAG_TLP_IN_FLIGHT;
                        self.aux[idx].sent.tlp_probe_seq = Some(ps);
                        self.aux[idx].retransmits_total += 1;
                    }
                }
            }

            // 6. Zero-Window Persist timer.
            if timers.persist_deadline_us > 0 && now_us >= timers.persist_deadline_us {
                fired += 1;
                if hot.snd_wnd == 0 && !self.tx_bufs[idx].is_empty() {
                    // Emit zero-window probe (1 byte if snd_nxt == snd_una else 0-byte snd_una-1).
                    opts.persist_probes_sent = opts.persist_probes_sent.saturating_add(1);
                    let backoff = (hot.rto_us as u64)
                        .saturating_mul(1u64 << opts.persist_probes_sent.min(6))
                        .clamp(self.config.min_rto_us as u64, 60_000_000);
                    timers.persist_deadline_us = now_us.saturating_add(backoff);
                    self.emit_zero_window_probe(idx, &tuple, &hot, now_us, sink);
                } else {
                    timers.persist_deadline_us = 0;
                    warm.warm_flags &= !WARM_FLAG_PERSIST_ACTIVE;
                    opts.persist_probes_sent = 0;
                }
            }

            // 7. Retransmission Timeout (RTO, RFC 6298 + PLPMTUD black-hole check).
            if timers.rto_deadline_us > 0 && now_us >= timers.rto_deadline_us {
                fired += 1;
                warm.rto_count = warm.rto_count.saturating_add(1);
                self.aux[idx].retransmits_total += 1;

                let max_retries = if matches!(state, TcpState::SynSent | TcpState::SynReceived) {
                    opts.syn_retries.max(1)
                } else {
                    opts.max_retransmits.max(1)
                };

                if warm.rto_count > max_retries {
                    self.abort_connection_locked(
                        h,
                        &tuple,
                        &mut hot,
                        &mut meta,
                        &mut timers,
                        ETIMEDOUT.0,
                        actions,
                    );
                    continue;
                }

                // Exponential RTO backoff clamped to max_rto_us.
                hot.rto_us = hot
                    .rto_us
                    .saturating_mul(2)
                    .clamp(self.config.min_rto_us, self.config.max_rto_us);
                timers.rto_deadline_us = now_us.saturating_add(hot.rto_us as u64);
                timers.tlp_deadline_us = 0;
                warm.warm_flags &= !WARM_FLAG_TLP_IN_FLIGHT;
                self.aux[idx].rack_reo_deadline_us = 0;

                match state {
                    TcpState::SynSent => {
                        self.emit_syn(idx, &tuple, &hot, now_us, false, sink);
                    }
                    TcpState::SynReceived => {
                        self.emit_syn(idx, &tuple, &hot, now_us, true, sink);
                    }
                    TcpState::Established
                    | TcpState::CloseWait
                    | TcpState::FinWait1
                    | TcpState::Closing
                    | TcpState::LastAck => {
                        // RFC 4821 PLPMTUD black-hole check!
                        let eff_mss = self.effective_mss(&tuple, &warm, &opts);
                        if self.config.enable_plpmtud {
                            if warm.plpmtu_probe_size > 0 {
                                // Active PLPMTUD probe timed out -> lower search ceiling below failed probe!
                                self.aux[idx].plpmtu_ceiling_mss =
                                    warm.plpmtu_probe_size.saturating_sub(1);
                                warm.plpmtu_probe_size = 0;
                                self.aux[idx].plpmtu_probe_end_seq = None;
                            }
                            if rack::on_rto_blackhole_check(
                                &mut warm,
                                tuple.ip_version,
                                eff_mss as u16,
                            )
                            .is_some()
                            {
                                self.aux[idx].plpmtu_ceiling_mss =
                                    (eff_mss as u16).saturating_sub(1);
                            }
                        }
                        let new_eff_mss = self.effective_mss(&tuple, &warm, &opts);
                        self.aux[idx].scoreboard.reset();
                        self.aux[idx].high_rxt = hot.snd_una;
                        warm.snd_scoreboard = [(0, 0); 4];
                        warm.snd_scoreboard_count = 0;
                        hot.ca_state = CaState::Loss as u8;
                        hot.flags |= HOT_FLAG_IN_RECOVERY;
                        warm.recover_seq = hot.snd_nxt;
                        self.aux[idx].recovery_tsval = self.current_tsval(idx, &hot, now_us);
                        if !self.aux[idx].prior_cc.valid {
                            self.aux[idx].undo_retrans = 0;
                        }

                        self.aux[idx].hystart = None;
                        congestion::on_rto(
                            CongestionAlgo::from_u8(tuple.cc_algo),
                            &mut hot,
                            &mut warm,
                            new_eff_mss,
                            &mut self.aux[idx].prior_cc,
                        );
                        self.record_loss_event(idx, LossEventKind::Rto, &hot, now_us);

                        // Retransmit starting from snd_una (data or FIN).
                        let avail_tx = self.tx_bufs[idx].len();
                        if avail_tx > 0 {
                            let len = avail_tx.min(new_eff_mss as usize);
                            let include_fin = (hot.flags & HOT_FLAG_FIN_SENT) != 0
                                && len == avail_tx
                                && hot.snd_una.wrapping_add(len as u32 + 1) == hot.snd_nxt;
                            let rxt_seq = hot.snd_una;
                            self.emit_data_segment(
                                idx,
                                &tuple,
                                &mut hot,
                                &mut warm,
                                &mut meta,
                                rxt_seq,
                                0,
                                len,
                                new_eff_mss,
                                include_fin,
                                now_us,
                                true,
                                sink,
                            );
                            self.aux[idx].high_rxt = rxt_seq.wrapping_add(len as u32);
                            self.aux[idx].undo_retrans =
                                self.aux[idx].undo_retrans.saturating_add(1);
                        } else if (hot.flags & HOT_FLAG_FIN_SENT) != 0
                            && seq_lt(hot.snd_una, hot.snd_nxt)
                        {
                            self.emit_fin_only(idx, &tuple, &hot, hot.snd_una, now_us, sink);
                        }
                    }
                    _ => {
                        timers.rto_deadline_us = 0;
                    }
                }
            }

            // 8. TCP Keepalive timer (`SO_KEEPALIVE`).
            if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0
                && timers.keepalive_deadline_us > 0
                && now_us >= timers.keepalive_deadline_us
                && matches!(state, TcpState::Established | TcpState::CloseWait)
            {
                fired += 1;
                if opts.keepalive_probes_sent >= opts.keepcnt {
                    self.abort_connection_locked(
                        h,
                        &tuple,
                        &mut hot,
                        &mut meta,
                        &mut timers,
                        ETIMEDOUT.0,
                        actions,
                    );
                    continue;
                }
                opts.keepalive_probes_sent = opts.keepalive_probes_sent.saturating_add(1);
                if opts.user_timeout_ms > 0 && timers.user_timeout_start_us == 0 {
                    timers.user_timeout_start_us = now_us;
                }
                timers.keepalive_deadline_us =
                    now_us.saturating_add((opts.keepintvl_secs as u64).max(1) * 1_000_000);
                self.emit_keepalive_probe(idx, &tuple, &hot, now_us, sink);
            }

            // Clear deadlines that `poll_timers` never services in the current state/options so
            // `next_timer_deadline_us` and `poll_timers` agree and a past deadline can never spin.
            if state != TcpState::TimeWait
                && !(state == TcpState::FinWait2 && (hot.flags & HOT_FLAG_USER_CLOSED) != 0)
            {
                timers.timewait_deadline_us = 0;
            }
            if (opts.opt_flags & OPT_FLAG_CORK) == 0 {
                self.aux[idx].cork_since_us = 0;
            }
            if !self.config.enable_tlp
                || !seq_lt(hot.snd_una, hot.snd_nxt)
                || !matches!(
                    state,
                    TcpState::Established | TcpState::CloseWait | TcpState::FinWait1
                )
            {
                timers.tlp_deadline_us = 0;
            }
            if (opts.opt_flags & OPT_FLAG_KEEPALIVE) == 0
                || !matches!(state, TcpState::Established | TcpState::CloseWait)
            {
                timers.keepalive_deadline_us = 0;
            }

            hot.encode(self.hot.row_bytes_mut(idx));
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            timers.encode(self.timers.row_bytes_mut(idx));
            opts.encode(self.opts.row_bytes_mut(idx));

            if let Some(next_us) = self.slot_deadline_us_parts(state, &hot, &timers, &opts, idx) {
                self.arm_timer(idx, next_us);
            }
        }
        fired
    }

    fn slot_deadline_us_parts(
        &self,
        state: TcpState,
        hot: &TcpHotRow,
        timers: &TimersRow,
        opts: &TcpOptsRow,
        idx: usize,
    ) -> Option<u64> {
        if state == TcpState::Closed {
            return None;
        }
        let timewait = if state == TcpState::TimeWait
            || (state == TcpState::FinWait2 && (hot.flags & HOT_FLAG_USER_CLOSED) != 0)
        {
            timers.timewait_deadline_us
        } else {
            0
        };
        let user_timeout = user_timeout_deadline_us(timers, opts);
        let cork = if (opts.opt_flags & OPT_FLAG_CORK) != 0 && self.aux[idx].cork_since_us > 0 {
            self.aux[idx]
                .cork_since_us
                .saturating_add(DEFAULT_CORK_TIMEOUT_US)
        } else {
            0
        };
        let tlp = if self.config.enable_tlp
            && seq_lt(hot.snd_una, hot.snd_nxt)
            && matches!(
                state,
                TcpState::Established | TcpState::CloseWait | TcpState::FinWait1
            ) {
            timers.tlp_deadline_us
        } else {
            0
        };
        let keepalive = if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0
            && matches!(state, TcpState::Established | TcpState::CloseWait)
        {
            timers.keepalive_deadline_us
        } else {
            0
        };
        [
            timewait,
            user_timeout,
            timers.delack_deadline_us,
            cork,
            self.aux[idx].rack_reo_deadline_us,
            tlp,
            timers.persist_deadline_us,
            timers.rto_deadline_us,
            keepalive,
        ]
        .into_iter()
        .filter(|&d| d > 0)
        .min()
    }

    fn slot_deadline_us(&self, idx: usize) -> Option<u64> {
        let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let state = hot.tcp_state();
        if state == TcpState::Closed {
            return None;
        }
        let timers = TimersRow::decode(self.timers.row_bytes(idx));
        let opts = TcpOptsRow::decode(self.opts.row_bytes(idx));
        self.slot_deadline_us_parts(state, &hot, &timers, &opts, idx)
    }

    /// Return the earliest armed timer deadline in this shard (for event-loop sleep scheduling).
    pub fn next_timer_deadline_us(&self) -> Option<u64> {
        let mut best: Option<u64> = None;
        for &slot in &self.timer_active {
            let idx = slot as usize;
            if (self.read_generation(idx) & 1) == 0 {
                continue;
            }
            if let Some(d) = self.slot_deadline_us(idx) {
                best = Some(match best {
                    Some(prev) => prev.min(d),
                    None => d,
                });
            }
        }
        best
    }

    // ========================================================================
    // ICMP Error Propagation (PMTUD / Unreachable)
    // ========================================================================

    #[allow(clippy::too_many_arguments)]
    pub fn on_icmp_packet_too_big(
        &mut self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        next_hop_mtu: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> bool {
        let key = FlowKey::new(local_ip, local_port, remote_ip, remote_port);
        let Some(h) = self.flow_map.get(&key) else {
            return false;
        };
        if !self.is_handle_live(h) {
            return false;
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let opt_overhead = if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            12
        } else {
            0
        };
        if let Some(new_mss) = rack::on_icmp_ptb(
            &mut warm,
            tuple.ip_version,
            next_hop_mtu,
            self.config.mtu,
            opt_overhead,
        ) {
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            // Immediately retransmit first unacked data at the smaller PMTU!
            if !self.tx_bufs[idx].is_empty() && seq_lt(hot.snd_una, hot.snd_nxt) {
                let len = self.tx_bufs[idx].len().min(new_mss as usize);
                let seq = hot.snd_una;
                self.emit_data_segment(
                    idx,
                    &tuple,
                    &mut hot,
                    &mut warm,
                    &mut meta,
                    seq,
                    0,
                    len,
                    new_mss as u32,
                    false,
                    now_us,
                    true,
                    sink,
                );
                hot.encode(self.hot.row_bytes_mut(idx));
                warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            }
            return true;
        }
        false
    }

    pub fn on_icmp_unreachable(
        &mut self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        errno: Errno,
        actions: &mut DeferredActions,
    ) -> bool {
        let key = FlowKey::new(local_ip, local_port, remote_ip, remote_port);
        let Some(h) = self.flow_map.get(&key) else {
            return false;
        };
        if !self.is_handle_live(h) {
            return false;
        }
        let idx = h.index as usize;
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        // RFC 1122: hard-fail non-synchronized SYN_SENT; store soft error on established connections.
        if hot.tcp_state() == TcpState::SynSent {
            self.abort_connection_locked(
                h,
                &tuple,
                &mut hot,
                &mut meta,
                &mut timers,
                errno.0,
                actions,
            );
        } else {
            meta.last_error = errno.0;
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            actions.push_wake(h.wait_token(), Readiness::ERR);
        }
        true
    }

    // ========================================================================
    // Internal TX Emission (Zero-Copy Scatter-Gather + GSO)
    // ========================================================================

    #[allow(clippy::too_many_arguments)]
    fn emit_pending_for_conn(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        meta: &mut BufMetaRow,
        timers: &mut TimersRow,
        opts: &mut TcpOptsRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> bool {
        if !matches!(
            hot.tcp_state(),
            TcpState::Established | TcpState::CloseWait | TcpState::FinWait1
        ) {
            return false;
        }

        let eff_mss = self.effective_mss(tuple, warm, opts);
        let mut emitted_any = false;
        let max_segs = if self.config.gso_enabled { 8 } else { 64 };

        for _ in 0..max_segs {
            let fin_already_sent = (hot.flags & HOT_FLAG_FIN_SENT) != 0;
            let in_flight = hot.snd_nxt.wrapping_sub(hot.snd_una) as usize;
            let tx_len = self.tx_bufs[idx].len();
            let unsent = tx_len.saturating_sub(in_flight);

            // Check if only queued FIN remains to be sent.
            if unsent == 0 {
                if (hot.flags & HOT_FLAG_FIN_QUEUED) != 0 && !fin_already_sent {
                    // Respect cwnd/snd_wnd before sending FIN if data is in flight!
                    let wnd_limit = hot.snd_wnd.min(hot.cwnd) as usize;
                    if in_flight == 0 || in_flight < wnd_limit {
                        let fin_seq = hot.snd_nxt;
                        hot.snd_nxt = hot.snd_nxt.wrapping_add(1);
                        hot.flags |= HOT_FLAG_FIN_SENT;
                        hot.flags &= !HOT_FLAG_FIN_QUEUED;
                        match hot.tcp_state() {
                            TcpState::Established => hot.state = TcpState::FinWait1 as u8,
                            TcpState::CloseWait => hot.state = TcpState::LastAck as u8,
                            _ => {}
                        }
                        self.emit_fin_only(idx, tuple, hot, fin_seq, now_us, sink);
                        if timers.rto_deadline_us == 0 {
                            timers.rto_deadline_us = now_us.saturating_add(hot.rto_us as u64);
                            self.arm_timer(idx, timers.rto_deadline_us);
                        }
                        emitted_any = true;
                    }
                }
                break;
            }

            // Zero-window check -> arm persist timer!
            if hot.snd_wnd == 0 {
                if (warm.warm_flags & WARM_FLAG_PERSIST_ACTIVE) == 0 {
                    warm.warm_flags |= WARM_FLAG_PERSIST_ACTIVE;
                    opts.persist_probes_sent = 0;
                    timers.persist_deadline_us = now_us
                        .saturating_add((hot.rto_us as u64).max(self.config.min_rto_us as u64));
                    self.arm_timer(idx, timers.persist_deadline_us);
                }
                break;
            }

            let pipe_limit = hot.snd_wnd.min(hot.cwnd) as usize;
            // RFC 6675 `pipe`: SACKed bytes have left the network.
            let pipe = in_flight.saturating_sub(self.aux[idx].scoreboard.sacked_bytes() as usize);
            let avail_wnd = (hot.snd_wnd as usize)
                .saturating_sub(in_flight)
                .min((hot.cwnd as usize).saturating_sub(pipe));
            if avail_wnd == 0 {
                break;
            }

            let fin_waiting = (hot.flags & HOT_FLAG_FIN_QUEUED) != 0 && !fin_already_sent;
            let to_send = unsent.min(avail_wnd);

            // TCP_CORK: hold partial segments (< MSS) unless FIN is queued!
            let cork = (opts.opt_flags & OPT_FLAG_CORK) != 0;
            if cork && to_send < (eff_mss as usize) && !fin_waiting {
                break;
            }

            // Nagle's algorithm (RFC 896 / Minshall): hold partial segments if unacked data is in flight!
            let nodelay = (opts.opt_flags & OPT_FLAG_NODELAY) != 0;
            if !nodelay && !cork && to_send < (eff_mss as usize) && in_flight > 0 && !fin_waiting {
                break;
            }

            // Compute actual segment size (single MSS or up to 64 KiB GSO frame).
            let send_len = if self.config.gso_enabled && to_send > (eff_mss as usize) {
                let ip_hdr = if tuple.ip_version == 4 {
                    IPV4_HDR_LEN
                } else {
                    IPV6_HDR_LEN
                };
                let opt_len = if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                    12
                } else {
                    0
                };
                let max_gso =
                    (NIC_MAX_GSO_PAYLOAD_LEN as usize) - ip_hdr - TCP_MIN_HDR_LEN - opt_len;
                let max_multi = (max_gso / (eff_mss as usize)).max(1) * (eff_mss as usize);
                to_send.min(max_multi)
            } else {
                // PLPMTUD probe sizing ONLY when no probe is in flight AND enough data exists!
                let mut seg_len = to_send.min(eff_mss as usize);
                if self.config.enable_plpmtud
                    && warm.plpmtu_state == rack::PLPMTUD_STATE_SEARCHING
                    && warm.plpmtu_probe_size == 0
                {
                    let max_mss = if self.aux[idx].plpmtu_ceiling_mss > 0 {
                        self.aux[idx]
                            .plpmtu_ceiling_mss
                            .min(tuple.local_mss.min(tuple.remote_mss))
                    } else {
                        tuple.local_mss.min(tuple.remote_mss)
                    };
                    if let Some(probe) = rack::next_plpmtu_probe_mss(warm, eff_mss as u16, max_mss)
                    {
                        if to_send >= (probe as usize) {
                            seg_len = probe as usize;
                            self.aux[idx].plpmtu_probe_end_seq =
                                Some(hot.snd_nxt.wrapping_add(probe as u32));
                        } else {
                            // Not enough data to send a full probe yet -> cancel probe mark.
                            warm.plpmtu_probe_size = 0;
                        }
                    }
                }
                seg_len
            };

            let seq = hot.snd_nxt;
            let include_fin =
                fin_waiting && send_len == unsent && (in_flight + send_len) < pipe_limit;

            hot.snd_nxt = hot
                .snd_nxt
                .wrapping_add(send_len as u32)
                .wrapping_add(u32::from(include_fin));
            if include_fin {
                hot.flags |= HOT_FLAG_FIN_SENT;
                hot.flags &= !HOT_FLAG_FIN_QUEUED;
                match hot.tcp_state() {
                    TcpState::Established => hot.state = TcpState::FinWait1 as u8,
                    TcpState::CloseWait => hot.state = TcpState::LastAck as u8,
                    _ => {}
                }
            }

            let ok = self.emit_data_segment(
                idx,
                tuple,
                hot,
                warm,
                meta,
                seq,
                in_flight,
                send_len,
                eff_mss,
                include_fin,
                now_us,
                false,
                sink,
            );
            if !ok {
                // Sink backpressure: roll back snd_nxt and queue for later drain!
                hot.snd_nxt = seq;
                if include_fin {
                    hot.flags &= !HOT_FLAG_FIN_SENT;
                    hot.flags |= HOT_FLAG_FIN_QUEUED;
                }
                self.mark_tx_pending(idx);
                break;
            }

            if timers.rto_deadline_us == 0 {
                timers.rto_deadline_us = now_us.saturating_add(hot.rto_us as u64);
                self.arm_timer(idx, timers.rto_deadline_us);
            }
            if opts.user_timeout_ms > 0 && timers.user_timeout_start_us == 0 {
                timers.user_timeout_start_us = now_us;
                self.arm_timer(idx, user_timeout_deadline_us(timers, opts));
            }
            if self.config.enable_tlp && !self.tlp_blocked(idx, hot) {
                let flight = hot.snd_nxt.wrapping_sub(hot.snd_una);
                timers.tlp_deadline_us = SentSegTracker::compute_tlp_deadline(
                    hot,
                    warm,
                    flight,
                    eff_mss,
                    timers.rto_deadline_us,
                    now_us,
                );
                if timers.tlp_deadline_us > 0 {
                    self.arm_timer(idx, timers.tlp_deadline_us);
                }
            }
            emitted_any = true;
        }

        emitted_any
    }

    /// RFC 8985 §7.2 / §8: no PTO in recovery, once data is SACKed, or beside the reorder timer.
    #[inline]
    fn tlp_blocked(&self, idx: usize, hot: &TcpHotRow) -> bool {
        (hot.flags & HOT_FLAG_IN_RECOVERY) != 0
            || !self.aux[idx].scoreboard.is_empty()
            || self.aux[idx].rack_reo_deadline_us > 0
    }

    #[cold]
    #[inline(never)]
    fn enter_fast_recovery(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        eff_mss: u32,
        now_us: u64,
    ) {
        hot.flags |= HOT_FLAG_IN_RECOVERY;
        hot.ca_state = CaState::Recovery as u8;
        warm.recover_seq = hot.snd_nxt;
        self.aux[idx].recovery_tsval = self.current_tsval(idx, hot, now_us);
        self.aux[idx].undo_retrans = 0;
        self.aux[idx].high_rxt = hot.snd_una;
        self.aux[idx].prr = Prr {
            recover_fs: hot.snd_nxt.wrapping_sub(hot.snd_una),
            ..Prr::default()
        };
        self.aux[idx].hystart = None;
        congestion::on_loss(
            CongestionAlgo::from_u8(tuple.cc_algo),
            hot,
            warm,
            eff_mss,
            now_us,
            &mut self.aux[idx].prior_cc,
        );
        self.record_loss_event(idx, LossEventKind::FastRecovery, hot, now_us);
    }

    /// Linux `tcp_disordered_ack`: a duplicate pure ACK that changes no window and is no older
    /// than an RTO was only overtaken by a later segment, so PAWS lets it through.
    #[cold]
    fn paws_disordered_ack(
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        seg: &ParsedTcpSegment<'_>,
        tsval: u32,
    ) -> bool {
        let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tuple.snd_wscale
        } else {
            0
        };
        let may_update_window = seq_gt(seg.ack, hot.snd_una)
            || seq_gt(seg.seq, hot.snd_wl1)
            || (seg.seq == hot.snd_wl1 && (u32::from(seg.window) << shift) > hot.snd_wnd);
        (seg.flags & TCP_ACK) != 0
            && seg.seg_len() == 0
            && seg.seq == hot.rcv_nxt
            && seg.ack == hot.snd_una
            && !may_update_window
            && hot.ts_recent.wrapping_sub(tsval) <= hot.rto_us / 1_000
    }

    /// RFC 6675 `HighRxt`; a value outside `[snd_una, snd_nxt]` is stale.
    #[inline]
    fn high_rxt(&self, idx: usize, hot: &TcpHotRow) -> u32 {
        let h = self.aux[idx].high_rxt;
        if seq_gt(h, hot.snd_una) && seq_le(h, hot.snd_nxt) {
            h
        } else {
            hot.snd_una
        }
    }

    #[cold]
    #[inline(never)]
    fn record_loss_event(&mut self, idx: usize, kind: LossEventKind, hot: &TcpHotRow, now_us: u64) {
        match kind {
            LossEventKind::FastRecovery => self.recovery.fast_recoveries += 1,
            LossEventKind::Rto => self.recovery.rtos += 1,
            LossEventKind::Undo => self.recovery.undos += 1,
            LossEventKind::Exit => {}
        }
        if let Some(trace) = &mut self.loss_trace {
            let aux = &self.aux[idx];
            trace.push(LossEvent {
                at_us: now_us,
                slot: idx as u32,
                kind,
                cwnd: hot.cwnd,
                ssthresh: hot.ssthresh,
                flight: hot.snd_nxt.wrapping_sub(hot.snd_una),
                sacked: aux.scoreboard.sacked_bytes(),
                retransmits: aux.retransmits_total,
            });
        }
    }

    /// Starts (or stops and clears) recording every [`LossEvent`] of this shard.
    pub fn set_loss_trace(&mut self, on: bool) {
        self.loss_trace = on.then(Vec::new);
    }

    pub fn take_loss_trace(&mut self) -> Vec<LossEvent> {
        self.loss_trace
            .as_mut()
            .map(core::mem::take)
            .unwrap_or_default()
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn retransmit_range(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        meta: &mut BufMetaRow,
        (start, end): (u32, u32),
        eff_mss: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        let len = end.wrapping_sub(start) as usize;
        let off = start.wrapping_sub(hot.snd_una) as usize;
        if len == 0 || off + len > self.tx_bufs[idx].len() {
            return;
        }
        self.emit_data_segment(
            idx, tuple, hot, warm, meta, start, off, len, eff_mss, false, now_us, true, sink,
        );
        // A RACK loss above unretransmitted holes leaves them to the SACK rules below HighRxt.
        let high_rxt = self.high_rxt(idx, hot);
        if seq_gt(end, high_rxt)
            && self.aux[idx]
                .scoreboard
                .first_unsacked(high_rxt, start, 1)
                .is_none()
        {
            self.aux[idx].high_rxt = end;
        }
        self.aux[idx].retransmits_total += 1;
        self.aux[idx].undo_retrans += 1;
    }

    /// RFC 6937 PRR on an ACK in fast recovery.
    fn reduce_cwnd(
        &mut self,
        idx: usize,
        hot: &mut TcpHotRow,
        acked: u32,
        sacked_before: u32,
        eff_mss: u32,
    ) {
        let sacked = self.aux[idx].scoreboard.sacked_bytes();
        let delivered = (acked + sacked).saturating_sub(sacked_before);
        let pipe = hot.snd_nxt.wrapping_sub(hot.snd_una).saturating_sub(sacked);
        hot.cwnd = self.aux[idx]
            .prr
            .cwnd(delivered, pipe, hot.ssthresh, eff_mss);
    }

    /// After an RTO: the next unSACKed segments above `HighRxt` and below the recovery point,
    /// while what was retransmitted and is not yet acknowledged fits in `cwnd`.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn retransmit_go_back_n(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        meta: &mut BufMetaRow,
        eff_mss: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        for _ in 0..64 {
            let from = self.high_rxt(idx, hot);
            if from.wrapping_sub(hot.snd_una) >= hot.cwnd {
                break;
            }
            let Some(range) =
                self.aux[idx]
                    .scoreboard
                    .first_unsacked(from, warm.recover_seq, eff_mss)
            else {
                break;
            };
            self.retransmit_range(idx, tuple, hot, warm, meta, range, eff_mss, now_us, sink);
            if !seq_gt(self.high_rxt(idx, hot), from) {
                break;
            }
        }
    }

    /// Zero-copy scatter-gather data segment serializer writing directly from `ExtentRingBuf`
    /// into `sink`'s TX slice with zero intermediate `Vec` allocations or scratch copies!
    #[allow(clippy::too_many_arguments)]
    fn emit_data_segment(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        warm: &mut SackCubicRackRow,
        meta: &mut BufMetaRow,
        seq: u32,
        tx_offset: usize,
        payload_len: usize,
        eff_mss: u32,
        include_fin: bool,
        now_us: u64,
        is_retransmit: bool,
        sink: &mut impl TxFrameSink,
    ) -> bool {
        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }

        let mut flags = TCP_ACK;
        if payload_len > 0 && tx_offset + payload_len == self.tx_bufs[idx].len() {
            flags |= TCP_PSH;
        }
        if include_fin {
            flags |= TCP_FIN;
        }
        if (warm.warm_flags & WARM_FLAG_ECN_CWR_NEEDED) != 0 {
            flags |= TCP_CWR;
            warm.warm_flags &= !WARM_FLAG_ECN_CWR_NEEDED;
            if let Some(v2) = &mut self.ecn_v2 {
                let mut ecn_row = EcnTelemetryV2Row::decode(v2.row_bytes(idx));
                ecn_row.cwr_sent = ecn_row.cwr_sent.saturating_add(1);
                ecn_row.encode(v2.row_bytes_mut(idx));
            }
        }
        if (warm.warm_flags & WARM_FLAG_ECN_ECHO) != 0 {
            flags |= TCP_ECE;
        }

        let adv_wnd = self.advertised_window_field(tuple, hot, meta);
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let dscp_ecn = if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 && !is_retransmit {
            0x02 // ECT(0)
        } else {
            0
        };

        let total_len = tcp_packet_len(tuple.ip_version, &opts, payload_len);
        let is_gso = self.config.gso_enabled && payload_len > (eff_mss as usize);

        let mut nic_flags = 0u16;
        if self.config.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        if (tuple.flags & TUPLE_FLAG_DEDICATED_INGRESS) != 0 {
            nic_flags |= NIC_FLAG_DEDICATED_INGRESS;
        } else if (tuple.flags & TUPLE_FLAG_LOOPBACK) == 0 {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        let gso_mss = if is_gso {
            nic_flags |= NIC_FLAG_GSO;
            eff_mss as u16
        } else {
            0
        };
        let frame_meta = NicFrameMeta::new(nic_flags, gso_mss, total_len as u32);
        let tx_params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq,
            ack: hot.rcv_nxt,
            flags,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn,
            options: &opts,
            csum: self.config.checksum,
        };

        let tx_buf = &self.tx_bufs[idx];
        let ok = sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_from_extents(dst, &tx_params, tx_buf, tx_offset, payload_len);
        });
        if !ok {
            return false;
        }

        hot.last_ack_sent = hot.rcv_nxt;
        self.aux[idx].prr.out = self.aux[idx].prr.out.wrapping_add(payload_len as u32);
        self.aux[idx].last_data_sent_us = now_us;
        self.aux[idx].last_ack_sent_us = now_us;
        if self.config.enable_rack && payload_len > 0 {
            self.aux[idx].sent.record_sent(
                seq,
                seq.wrapping_add(payload_len as u32),
                now_us,
                is_retransmit,
            );
        }
        if self.config.hystart_min_rtt_thresh_us > 0
            && !is_retransmit
            && payload_len > 0
            && hot.cwnd < hot.ssthresh
            && hot.cwnd < meta.max_snd_wnd
            && (hot.flags & HOT_FLAG_IN_RECOVERY) == 0
        {
            let hs = self.aux[idx]
                .hystart
                .get_or_insert_with(|| Box::new(HyStartState::default()));
            hs.record_send(seq.wrapping_add(payload_len as u32), hot.cwnd, now_us);
        }

        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_out += 1;
        stats.bytes_out += payload_len as u64;
        stats.encode(self.stats.row_bytes_mut(idx));
        true
    }

    fn emit_syn(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        now_us: u64,
        is_syn_ack: bool,
        sink: &mut impl TxFrameSink,
    ) {
        let opts = TcpOptions {
            mss: Some(tuple.local_mss),
            window_scale: if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                Some(tuple.rcv_wscale)
            } else {
                None
            },
            sack_permitted: (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0,
            timestamp: if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                Some((
                    self.current_tsval(idx, hot, now_us),
                    if is_syn_ack { hot.ts_recent } else { 0 },
                ))
            } else {
                None
            },
            ..Default::default()
        };

        let mut flags = TCP_SYN;
        if is_syn_ack {
            flags |= TCP_ACK;
            if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 {
                flags |= TCP_ECE;
            }
        } else if (tuple.flags & TUPLE_FLAG_ECN_NEGOTIATED) != 0 {
            flags |= TCP_ECE | TCP_CWR;
        }

        // RFC 7323 §2.2: SYN and SYN-ACK window field MUST NOT be scaled!
        let unscaled_wnd = hot.rcv_wnd.min(u16::MAX as u32) as u16;
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);

        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: tuple.iss,
            ack: if is_syn_ack { hot.rcv_nxt } else { 0 },
            flags,
            window: unscaled_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_out += 1;
        stats.encode(self.stats.row_bytes_mut(idx));
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ack(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &mut TcpHotRow,
        meta: &mut BufMetaRow,
        timers: &mut TimersRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }
        if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
            let max_blocks = if opts.timestamp.is_some() { 3 } else { 4 };
            let (blocks, count) = self.aux[idx].ooo.build_sack_option(max_blocks);
            opts.sack_blocks = blocks;
            opts.sack_count = count;
        }

        let adv_wnd = self.advertised_window_field(tuple, hot, meta);
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);

        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: hot.snd_nxt,
            ack: hot.rcv_nxt,
            flags: TCP_ACK,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
        hot.last_ack_sent = hot.rcv_nxt;
        hot.flags &= !HOT_FLAG_NEED_ACK;
        timers.delack_deadline_us = 0;
        self.aux[idx].last_ack_sent_us = now_us;

        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_out += 1;
        stats.encode(self.stats.row_bytes_mut(idx));
    }

    fn emit_fin_only(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        fin_seq: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }
        let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tuple.rcv_wscale
        } else {
            0
        };
        let adv_wnd = (hot.rcv_wnd >> shift).min(u16::MAX as u32) as u16;
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);

        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: fin_seq,
            ack: hot.rcv_nxt,
            flags: TCP_FIN | TCP_ACK,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
        let mut stats = StatsRow::decode(self.stats.row_bytes(idx));
        stats.segs_out += 1;
        stats.encode(self.stats.row_bytes_mut(idx));
    }

    fn emit_zero_window_probe(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        // Send 1-byte zero-window probe at snd_una (if buffered) or 0-byte at snd_una - 1.
        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }
        let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tuple.rcv_wscale
        } else {
            0
        };
        let adv_wnd = (hot.rcv_wnd >> shift).min(u16::MAX as u32) as u16;
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let probe_seq = hot.snd_una.wrapping_sub(1);
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);
        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: probe_seq,
            ack: hot.rcv_nxt,
            flags: TCP_ACK,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
    }

    fn emit_keepalive_probe(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        self.emit_zero_window_probe(idx, tuple, hot, now_us, sink);
    }

    /// RFC 5961 §7 per-second challenge-ACK token bucket using the stack's deterministic clock.
    #[inline]
    fn consume_challenge_ack_budget(&mut self, now_us: u64) -> bool {
        let sec = now_us / 1_000_000;
        if sec != self.challenge_ack_epoch_sec {
            self.challenge_ack_epoch_sec = sec;
            self.challenge_ack_count_in_sec = 0;
        }
        if self.challenge_ack_count_in_sec >= self.config.challenge_ack_limit {
            self.challenge_acks_suppressed += 1;
            return false;
        }
        self.challenge_ack_count_in_sec += 1;
        self.challenge_acks_sent += 1;
        true
    }

    fn maybe_send_challenge_ack(
        &mut self,
        idx: usize,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        if !self.consume_challenge_ack_budget(now_us) {
            return;
        }

        let mut opts = TcpOptions::default();
        if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
            opts.timestamp = Some((self.current_tsval(idx, hot, now_us), hot.ts_recent));
        }
        let shift = if (tuple.flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
            tuple.rcv_wscale
        } else {
            0
        };
        let adv_wnd = (hot.rcv_wnd >> shift).min(u16::MAX as u32) as u16;
        let ipv4_id = self.next_ipv4_id(idx);
        let src_ip = tuple.local_addr();
        let dst_ip = tuple.remote_addr();
        let total_len = tcp_packet_len(tuple.ip_version, &opts, 0);
        let frame_meta = self.control_frame_meta(tuple, total_len);
        let params = TcpTxParams {
            src_ip: &src_ip,
            dst_ip: &dst_ip,
            src_port: tuple.local_port,
            dst_port: tuple.remote_port,
            seq: hot.snd_nxt,
            ack: hot.rcv_nxt,
            flags: TCP_ACK,
            window: adv_wnd,
            ipv4_id,
            ttl: tuple.ttl,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn emit_stateless_rst(
        &self,
        src_ip: &IpAddrBytes,
        dst_ip: &IpAddrBytes,
        src_port: u16,
        dst_port: u16,
        seq: u32,
        ack: u32,
        with_ack: bool,
        sink: &mut impl TxFrameSink,
    ) {
        let opts = TcpOptions::default();
        let total_len = tcp_packet_len(src_ip.version, &opts, 0);
        let mut nic_flags = 0u16;
        if self.config.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        if !(src_ip.is_loopback() && dst_ip.is_loopback()) {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        let frame_meta = NicFrameMeta::new(nic_flags, 0, total_len as u32);
        let params = TcpTxParams {
            src_ip,
            dst_ip,
            src_port,
            dst_port,
            seq,
            ack: if with_ack { ack } else { 0 },
            flags: if with_ack { TCP_RST | TCP_ACK } else { TCP_RST },
            window: 0,
            ipv4_id: 0,
            ttl: 64,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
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

    // ========================================================================
    // Accessors, Options & Diagnostics
    // ========================================================================

    pub fn state(&self, h: ConnHandle) -> Option<TcpState> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(TcpHotRow::decode(self.hot.row_bytes(h.index as usize)).tcp_state())
    }

    /// Number of unread bytes currently buffered in this connection's receive queue (`FIONREAD`).
    pub fn unread_bytes(&self, h: ConnHandle) -> Option<usize> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(self.rx_bufs[h.index as usize].len())
    }

    pub fn tuple(&self, h: ConnHandle) -> Option<ConnTupleRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(ConnTupleRow::decode(
            self.tuples.row_bytes(h.index as usize),
        ))
    }

    pub fn hot_row(&self, h: ConnHandle) -> Option<TcpHotRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(TcpHotRow::decode(self.hot.row_bytes(h.index as usize)))
    }

    pub fn warm_row(&self, h: ConnHandle) -> Option<SackCubicRackRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(SackCubicRackRow::decode(
            self.sack_cubic_rack.row_bytes(h.index as usize),
        ))
    }

    pub fn opts_row(&self, h: ConnHandle) -> Option<TcpOptsRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(TcpOptsRow::decode(self.opts.row_bytes(h.index as usize)))
    }

    pub fn buf_meta_row(&self, h: ConnHandle) -> Option<BufMetaRow> {
        if !self.is_handle_live(h) {
            return None;
        }
        Some(BufMetaRow::decode(
            self.buf_meta.row_bytes(h.index as usize),
        ))
    }

    pub fn set_opts_row(
        &mut self,
        h: ConnHandle,
        opts: TcpOptsRow,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let prev = TcpOptsRow::decode(self.opts.row_bytes(idx));
        opts.encode(self.opts.row_bytes_mut(idx));

        // Arm/disarm keepalive timer if toggled on an active connection.
        let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        if (opts.opt_flags & OPT_FLAG_KEEPALIVE) != 0
            && matches!(hot.tcp_state(), TcpState::Established | TcpState::CloseWait)
        {
            timers.keepalive_deadline_us =
                now_us.saturating_add((opts.keepidle_secs as u64).max(1) * 1_000_000);
            timers.encode(self.timers.row_bytes_mut(idx));
            self.arm_timer(idx, timers.keepalive_deadline_us);
        } else if (opts.opt_flags & OPT_FLAG_KEEPALIVE) == 0 && timers.keepalive_deadline_us != 0 {
            timers.keepalive_deadline_us = 0;
            timers.encode(self.timers.row_bytes_mut(idx));
        }
        if opts.user_timeout_ms != prev.user_timeout_ms {
            self.arm_timer(idx, user_timeout_deadline_us(&timers, &opts));
        }

        // Flush immediately if TCP_CORK was cleared or TCP_NODELAY enabled!
        let uncorked =
            (prev.opt_flags & OPT_FLAG_CORK) != 0 && (opts.opt_flags & OPT_FLAG_CORK) == 0;
        let nodelay_on =
            (prev.opt_flags & OPT_FLAG_NODELAY) == 0 && (opts.opt_flags & OPT_FLAG_NODELAY) != 0;
        if uncorked || nodelay_on {
            self.aux[idx].cork_since_us = 0;
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let mut warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
            let mut opts_mut = opts;
            self.emit_pending_for_conn(
                idx,
                &tuple,
                &mut hot,
                &mut warm,
                &mut meta,
                &mut timers,
                &mut opts_mut,
                now_us,
                sink,
            );
            hot.encode(self.hot.row_bytes_mut(idx));
            warm.encode(self.sack_cubic_rack.row_bytes_mut(idx));
            meta.encode(self.buf_meta.row_bytes_mut(idx));
            timers.encode(self.timers.row_bytes_mut(idx));
        }

        Ok(())
    }

    pub fn set_congestion_algo(
        &mut self,
        h: ConnHandle,
        algo: CongestionAlgo,
    ) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        tuple.cc_algo = algo as u8;
        tuple.encode(self.tuples.row_bytes_mut(idx));
        Ok(())
    }

    pub fn set_ttl(&mut self, h: ConnHandle, ttl: u8) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        tuple.ttl = ttl;
        tuple.encode(self.tuples.row_bytes_mut(idx));
        Ok(())
    }

    pub fn set_sndbuf(&mut self, h: ConnHandle, size: u32) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        self.tx_bufs[idx].set_capacity(size as usize);
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        meta.tx_cap = size;
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        Ok(())
    }

    pub fn set_rcvbuf(
        &mut self,
        h: ConnHandle,
        size: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<(), Errno> {
        if !self.is_handle_live(h) {
            return Err(Errno::EBADF);
        }
        let idx = h.index as usize;
        self.rx_bufs[idx].set_capacity(size as usize);
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        meta.rx_cap = size;
        meta.rcv_auto_target = size;
        let prev_wnd = hot.rcv_wnd;
        self.recompute_rcv_wnd(idx, &mut hot, &mut meta);
        if hot.rcv_wnd > prev_wnd
            && matches!(
                hot.tcp_state(),
                TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2
            )
        {
            let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
            self.emit_ack(idx, &tuple, &mut hot, &mut meta, &mut timers, now_us, sink);
            timers.encode(self.timers.row_bytes_mut(idx));
        }
        hot.encode(self.hot.row_bytes_mut(idx));
        meta.encode(self.buf_meta.row_bytes_mut(idx));
        Ok(())
    }

    pub fn take_last_error(&mut self, h: ConnHandle) -> i32 {
        if !self.is_handle_live(h) {
            return 0;
        }
        let idx = h.index as usize;
        let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
        let err = meta.last_error;
        if err != 0 {
            meta.last_error = 0;
            meta.encode(self.buf_meta.row_bytes_mut(idx));
        }
        err
    }

    pub fn mark_accepted(&mut self, h: ConnHandle) {
        if !self.is_handle_live(h) {
            return;
        }
        let idx = h.index as usize;
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        tuple.flags |= TUPLE_FLAG_ACCEPTED;
        tuple.encode(self.tuples.row_bytes_mut(idx));
    }

    pub fn count_syn_received_for_listener(&self, listener_id: u32) -> usize {
        let mut count = 0usize;
        for idx in 0..(self.next_slot as usize) {
            if (self.read_generation(idx) & 1) == 0 {
                continue;
            }
            let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            if hot.tcp_state() == TcpState::SynReceived {
                let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
                if tuple.listener_id == listener_id {
                    count += 1;
                }
            }
        }
        count
    }

    /// Record the VFS socket inode (`FileDescription` handle) for `/proc/net/tcp{,6}`.
    pub fn set_inode(&mut self, h: ConnHandle, inode: u64) {
        if self.is_handle_live(h) {
            self.aux[h.index as usize].inode = inode;
        }
    }

    /// Collect `/proc/net/tcp` & `/proc/net/tcp6` rows for all live connections in this shard.
    pub fn collect_proc_entries(&self, out: &mut Vec<TcpProcEntry>) {
        for idx in 0..(self.next_slot as usize) {
            let slot_gen = self.read_generation(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let state = hot.tcp_state();
            if state == TcpState::Closed {
                continue;
            }
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            out.push(TcpProcEntry {
                handle: ConnHandle::new(self.shard_id, idx as u32, slot_gen),
                inode: self.aux[idx].inode,
                ip_version: tuple.ip_version,
                local_ip: tuple.local_addr(),
                local_port: tuple.local_port,
                remote_ip: tuple.remote_addr(),
                remote_port: tuple.remote_port,
                state,
                tx_queue: self.tx_bufs[idx].len() as u32,
                rx_queue: self.rx_bufs[idx].len() as u32,
                retransmits: warm.rto_count,
                rto_us: hot.rto_us,
            });
        }
    }

    // ========================================================================
    // T8 Snapshots, Restore, Clone Reset (Hazard B:F5.4) & M8 Schema Upgrades
    // ========================================================================

    pub fn clear_all_dirty(&mut self) {
        self.headers.clear_dirty_bits();
        self.tuples.clear_dirty_bits();
        self.hot.clear_dirty_bits();
        self.sack_cubic_rack.clear_dirty_bits();
        self.buf_meta.clear_dirty_bits();
        self.timers.clear_dirty_bits();
        self.opts.clear_dirty_bits();
        self.stats.clear_dirty_bits();
        if let Some(v2) = &mut self.ecn_v2 {
            v2.clear_dirty_bits();
        }
        if let Some(v3) = &mut self.rtt_ns_v3 {
            v3.clear_dirty_bits();
        }
    }

    pub fn mark_all_dirty(&mut self) {
        self.headers.mark_all_dirty();
        self.tuples.mark_all_dirty();
        self.hot.mark_all_dirty();
        self.sack_cubic_rack.mark_all_dirty();
        self.buf_meta.mark_all_dirty();
        self.timers.mark_all_dirty();
        self.opts.mark_all_dirty();
        self.stats.mark_all_dirty();
        if let Some(v2) = &mut self.ecn_v2 {
            v2.mark_all_dirty();
        }
        if let Some(v3) = &mut self.rtt_ns_v3 {
            v3.mark_all_dirty();
        }
    }

    /// Touch `count` hot rows (stride `stride`) for reproducible snapshot-pause benchmarking.
    pub fn touch_hot_rows(&mut self, count: usize, stride: usize) {
        let total = self.next_slot as usize;
        if total == 0 {
            return;
        }
        for i in 0..count {
            let idx = (i * stride) % total;
            let row = self.hot.row_bytes_mut(idx);
            let cur = u32::from_le_bytes(row[4..8].try_into().unwrap());
            row[4..8].copy_from_slice(&cur.wrapping_add(1460).to_le_bytes());
        }
    }

    /// Incremental dirty-page stop-the-world snapshot (copies ONLY dirty 4 KiB pages + CoW extent refs).
    pub fn snapshot_dirty(&mut self, out: &mut ShardSnapshot) {
        out.shard_id = self.shard_id;
        out.schema_version = self.schema_version;
        out.v3_activated = self.v3_activated;
        out.clock_base_us = (self.last_clock_us > 0).then_some(self.last_clock_us);
        out.live_connections = self.live_count;
        out.next_slot = self.next_slot;
        out.isn_counter = self.isn_counter;

        let mut pages = 0usize;
        pages += self.headers.snapshot_dirty_pages(&mut out.headers);
        pages += self.tuples.snapshot_dirty_pages(&mut out.tuples);
        pages += self.hot.snapshot_dirty_pages(&mut out.hot);
        pages += self
            .sack_cubic_rack
            .snapshot_dirty_pages(&mut out.sack_cubic_rack);
        pages += self.buf_meta.snapshot_dirty_pages(&mut out.buf_meta);
        pages += self.timers.snapshot_dirty_pages(&mut out.timers);
        pages += self.opts.snapshot_dirty_pages(&mut out.opts);
        pages += self.stats.snapshot_dirty_pages(&mut out.stats);

        if let Some(v2) = &mut self.ecn_v2 {
            let mut d = DirtyColumnPages::default();
            pages += v2.snapshot_dirty_pages(&mut d);
            out.ecn_v2 = Some(d);
        } else {
            out.ecn_v2 = None;
        }
        if let Some(v3) = &mut self.rtt_ns_v3 {
            let mut d = DirtyColumnPages::default();
            pages += v3.snapshot_dirty_pages(&mut d);
            out.rtt_ns_v3 = Some(d);
        } else {
            out.rtt_ns_v3 = None;
        }

        out.dirty_pages_total = pages;
        out.dirty_bytes_copied = pages * crate::buf::PAGE_SIZE;
        self.capture_extents_cow(out);
    }

    /// Full stop-the-world snapshot (all live column pages + CoW extent handles + OOO queues).
    pub fn snapshot_full(&mut self) -> ShardSnapshot {
        let headers = self.headers.snapshot_all_pages();
        let tuples = self.tuples.snapshot_all_pages();
        let hot = self.hot.snapshot_all_pages();
        let sack_cubic_rack = self.sack_cubic_rack.snapshot_all_pages();
        let buf_meta = self.buf_meta.snapshot_all_pages();
        let timers = self.timers.snapshot_all_pages();
        let opts = self.opts.snapshot_all_pages();
        let stats = self.stats.snapshot_all_pages();
        let ecn_v2 = self.ecn_v2.as_ref().map(|c| c.snapshot_all_pages());
        let rtt_ns_v3 = self.rtt_ns_v3.as_ref().map(|c| c.snapshot_all_pages());

        let mut pages = headers.page_indices.len()
            + tuples.page_indices.len()
            + hot.page_indices.len()
            + sack_cubic_rack.page_indices.len()
            + buf_meta.page_indices.len()
            + timers.page_indices.len()
            + opts.page_indices.len()
            + stats.page_indices.len();
        if let Some(d) = &ecn_v2 {
            pages += d.page_indices.len();
        }
        if let Some(d) = &rtt_ns_v3 {
            pages += d.page_indices.len();
        }

        let mut out = ShardSnapshot {
            shard_id: self.shard_id,
            schema_version: self.schema_version,
            v3_activated: self.v3_activated,
            clock_base_us: (self.last_clock_us > 0).then_some(self.last_clock_us),
            live_connections: self.live_count,
            next_slot: self.next_slot,
            isn_counter: self.isn_counter,
            dirty_pages_total: pages,
            dirty_bytes_copied: pages * crate::buf::PAGE_SIZE,
            headers,
            tuples,
            hot,
            sack_cubic_rack,
            buf_meta,
            timers,
            opts,
            stats,
            ecn_v2,
            rtt_ns_v3,
            extent_refs_snapshotted: 0,
            rx_snapshots: Vec::new(),
            tx_snapshots: Vec::new(),
            ooo_snapshots: Vec::new(),
        };
        self.capture_extents_cow(&mut out);
        out
    }

    fn capture_extents_cow(&mut self, out: &mut ShardSnapshot) {
        out.rx_snapshots.clear();
        out.tx_snapshots.clear();
        out.ooo_snapshots.clear();
        let mut extent_refs = 0usize;
        let mut still_active = Vec::with_capacity(self.non_empty_bufs.len());
        for &slot in &self.non_empty_bufs {
            let idx = slot as usize;
            let mut has_data = false;
            if !self.rx_bufs[idx].is_empty() {
                let s = self.rx_bufs[idx].snapshot_cow();
                extent_refs += s.extents.len();
                out.rx_snapshots.push((slot, s));
                has_data = true;
            }
            if !self.tx_bufs[idx].is_empty() {
                let s = self.tx_bufs[idx].snapshot_cow();
                extent_refs += s.extents.len();
                out.tx_snapshots.push((slot, s));
                has_data = true;
            }
            if has_data {
                still_active.push(slot);
            } else {
                self.buf_tracked[idx] = false;
            }
        }
        self.non_empty_bufs = still_active;
        out.extent_refs_snapshotted = extent_refs;

        // Also capture any non-empty OOO queues (rare, only active during packet loss).
        for idx in 0..(self.next_slot as usize) {
            if (self.read_generation(idx) & 1) == 0 || self.aux[idx].ooo.is_empty() {
                continue;
            }
            // Extract OOO segments non-destructively via clone.
            let mut cloned = self.aux[idx].ooo.clone();
            let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let mut segs = Vec::new();
            let mut cursor = hot.rcv_nxt;
            // Pop all segments in order by advancing cursor to each segment.
            while !cloned.is_empty() {
                let popped = cloned.pop_contiguous(cursor);
                if !popped.is_empty() {
                    for s in popped {
                        cursor = s.seq.wrapping_add(s.data.len() as u32);
                        segs.push((s.seq, s.data, s.has_fin));
                    }
                } else {
                    break;
                }
            }
            if !segs.is_empty() {
                out.ooo_snapshots.push((idx as u32, segs));
            }
        }
    }

    /// Reconstruct a live [`TcpShard`] from a full [`ShardSnapshot`], rebuilding
    /// transient `FlowMap`, active timer indices, and CoW extent rings from frozen columns.
    ///
    /// Preserves timestamps and deadlines verbatim (same-host clock base). For cross-host
    /// restore across differing monotonic clocks, use [`Self::restore_from_snapshot_at`].
    pub fn restore_from_snapshot(
        snap: &ShardSnapshot,
        config: TcpConfig,
    ) -> Result<Self, SnapshotError> {
        Self::restore_from_snapshot_at(snap, config, None, None)
    }

    /// Reconstruct a live [`TcpShard`] from a full [`ShardSnapshot`], rebasing RFC 7323
    /// `ts_offset`, `AuxConnState::tsval_clock_us`, RACK/CUBIC timestamps, and active timer
    /// deadlines from `src_clock_us.or(snap.clock_base_us)` onto `dst_now_us` when both are
    /// present. Legacy snapshots with no recorded clock base restore without rebasing.
    pub fn restore_from_snapshot_at(
        snap: &ShardSnapshot,
        config: TcpConfig,
        src_clock_us: Option<u64>,
        dst_now_us: Option<u64>,
    ) -> Result<Self, SnapshotError> {
        let headers = ColumnStore::restore_from_pages(&snap.headers)?;
        let tuples = ColumnStore::restore_from_pages(&snap.tuples)?;
        let mut hot = ColumnStore::restore_from_pages(&snap.hot)?;
        let mut sack_cubic_rack = ColumnStore::restore_from_pages(&snap.sack_cubic_rack)?;
        let buf_meta = ColumnStore::restore_from_pages(&snap.buf_meta)?;
        let mut timers = ColumnStore::restore_from_pages(&snap.timers)?;
        let mut opts = ColumnStore::restore_from_pages(&snap.opts)?;
        let stats = ColumnStore::restore_from_pages(&snap.stats)?;
        let ecn_v2 = match &snap.ecn_v2 {
            Some(d) => Some(ColumnStore::restore_from_pages(d)?),
            None => None,
        };
        let rtt_ns_v3 = match &snap.rtt_ns_v3 {
            Some(d) => Some(ColumnStore::restore_from_pages(d)?),
            None => None,
        };

        let rebase_pair = match (src_clock_us.or(snap.clock_base_us), dst_now_us) {
            (Some(src), Some(dst)) => Some((src, dst)),
            _ => None,
        };

        let n = snap.next_slot as usize;
        let mut rx_bufs = Vec::with_capacity(n);
        let mut tx_bufs = Vec::with_capacity(n);
        let mut aux = Vec::with_capacity(n);
        let mut buf_tracked = vec![false; n];
        let mut non_empty_bufs = Vec::new();
        let tx_queued = vec![false; n];
        let mut timer_tracked = vec![false; n];
        let mut timer_active = Vec::new();
        let mut flow_map = FlowMap::with_capacity((snap.live_connections * 2).max(64));
        let mut local_ports: HashMap<u16, Vec<u32>> = HashMap::new();
        let mut free_list = Vec::new();
        let mut live_count = 0usize;
        let mut earliest_armed = u64::MAX;

        for (idx, tracked) in timer_tracked.iter_mut().enumerate().take(n) {
            let meta = BufMetaRow::decode(buf_meta.row_bytes(idx));
            rx_bufs.push(ExtentRingBuf::new(meta.rx_cap.max(4096) as usize));
            tx_bufs.push(ExtentRingBuf::new(meta.tx_cap.max(4096) as usize));

            let slot_gen = u32::from_le_bytes(headers.row_bytes(idx).try_into().unwrap());
            let mut a = AuxConnState::default();
            if (slot_gen & 1) == 1 {
                live_count += 1;
                let h = ConnHandle::new(snap.shard_id, idx as u32, slot_gen);
                let tuple = ConnTupleRow::decode(tuples.row_bytes(idx));
                let mut hot_row = TcpHotRow::decode(hot.row_bytes(idx));
                let mut warm_row = SackCubicRackRow::decode(sack_cubic_rack.row_bytes(idx));
                let mut t_row = TimersRow::decode(timers.row_bytes(idx));
                let mut opts_row = TcpOptsRow::decode(opts.row_bytes(idx));

                if let Some((src_now, dst_now)) = rebase_pair {
                    // 1. Rebase RFC 7323 TSval offset and monotonic TSval floor.
                    hot_row.ts_offset = rebase_ts_offset(hot_row.ts_offset, src_now, dst_now);
                    hot_row.encode(hot.row_bytes_mut(idx));
                    a.tsval_clock_us = dst_now;

                    // 2. Rebase all active timer deadlines and past activity timestamps.
                    t_row.rto_deadline_us =
                        rebase_deadline(t_row.rto_deadline_us, src_now, dst_now);
                    t_row.delack_deadline_us =
                        rebase_deadline(t_row.delack_deadline_us, src_now, dst_now);
                    t_row.persist_deadline_us =
                        rebase_deadline(t_row.persist_deadline_us, src_now, dst_now);
                    t_row.keepalive_deadline_us =
                        rebase_deadline(t_row.keepalive_deadline_us, src_now, dst_now);
                    t_row.timewait_deadline_us =
                        rebase_deadline(t_row.timewait_deadline_us, src_now, dst_now);
                    t_row.tlp_deadline_us =
                        rebase_deadline(t_row.tlp_deadline_us, src_now, dst_now);
                    t_row.user_timeout_start_us =
                        rebase_past_timestamp(t_row.user_timeout_start_us, src_now, dst_now);
                    t_row.last_activity_us =
                        rebase_past_timestamp(t_row.last_activity_us, src_now, dst_now);
                    t_row.encode(timers.row_bytes_mut(idx));

                    // 3. Rebase RACK and CUBIC timestamps so post-restore loss detection and
                    //    congestion-avoidance epochs remain monotonic on the destination host.
                    let orig_warm = warm_row;
                    warm_row.rack_xmit_ts_us =
                        rebase_past_timestamp(warm_row.rack_xmit_ts_us, src_now, dst_now);
                    warm_row.cubic_epoch_start_us =
                        rebase_past_timestamp(warm_row.cubic_epoch_start_us, src_now, dst_now);
                    if warm_row != orig_warm {
                        warm_row.encode(sack_cubic_rack.row_bytes_mut(idx));
                    }
                    if warm_row.rack_xmit_ts_us > 0 {
                        a.sent.set_last_xmit_us(warm_row.rack_xmit_ts_us);
                    }

                    // 4. Restart truncated-u32 receive autotuning RTT window cleanly on dst clock.
                    if opts_row.rcv_auto_start_us != 0 {
                        opts_row.rcv_auto_start_us = 0;
                        opts_row.rcv_auto_bytes = 0;
                        opts_row.encode(opts.row_bytes_mut(idx));
                    }
                }

                let eff_mss = tuple.local_mss.min(tuple.remote_mss).max(536) as u32;
                a.scoreboard = SackScoreboard::restore_from_top4(
                    eff_mss,
                    warm_row.snd_scoreboard,
                    warm_row.snd_scoreboard_count,
                );
                // TS.Recent's age is not in the snapshot; PAWS ages it from the last ACK instead.
                a.last_ts_update_us = t_row.last_activity_us;

                if hot_row.tcp_state() != TcpState::Closed
                    && tuple.local_port != 0
                    && tuple.remote_port != 0
                {
                    flow_map.insert(
                        FlowKey {
                            ip_version: tuple.ip_version,
                            local_port: tuple.local_port,
                            remote_port: tuple.remote_port,
                            local_ip: tuple.local_ip,
                            remote_ip: tuple.remote_ip,
                        },
                        h,
                    );
                    local_ports
                        .entry(tuple.local_port)
                        .or_default()
                        .push(idx as u32);
                }

                let ut_deadline = user_timeout_deadline_us(&t_row, &opts_row);
                let slot_earliest = match (
                    t_row.earliest_deadline(),
                    (ut_deadline > 0).then_some(ut_deadline),
                ) {
                    (Some(x), Some(y)) => Some(x.min(y)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                };
                if let Some(d) = slot_earliest {
                    *tracked = true;
                    timer_active.push(idx as u32);
                    earliest_armed = earliest_armed.min(d);
                }
            } else {
                free_list.push(idx as u32);
            }
            aux.push(a);
        }

        // Restore CoW extent rings without copying 4 KiB bytes!
        for (slot, rxs) in &snap.rx_snapshots {
            let idx = *slot as usize;
            if idx < n {
                rx_bufs[idx] = ExtentRingBuf::restore_cow(rxs);
                if !buf_tracked[idx] {
                    buf_tracked[idx] = true;
                    non_empty_bufs.push(*slot);
                }
            }
        }
        for (slot, txs) in &snap.tx_snapshots {
            let idx = *slot as usize;
            if idx < n {
                tx_bufs[idx] = ExtentRingBuf::restore_cow(txs);
                if !buf_tracked[idx] {
                    buf_tracked[idx] = true;
                    non_empty_bufs.push(*slot);
                }
            }
        }
        for (slot, segs) in &snap.ooo_snapshots {
            let idx = *slot as usize;
            if idx < n {
                let rcv_nxt = TcpHotRow::decode(hot.row_bytes(idx)).rcv_nxt;
                for (seq, data, has_fin) in segs {
                    aux[idx].ooo.insert(rcv_nxt, *seq, data, *has_fin);
                }
            }
        }

        Ok(Self {
            shard_id: snap.shard_id,
            config,
            schema_version: snap.schema_version,
            v3_activated: snap.v3_activated,
            headers,
            tuples,
            hot,
            sack_cubic_rack,
            buf_meta,
            timers,
            opts,
            stats,
            ecn_v2,
            rtt_ns_v3,
            rx_bufs,
            tx_bufs,
            aux,
            extent_pool: ExtentFreeList::default(),
            non_empty_bufs,
            buf_tracked,
            tx_pending: Vec::new(),
            tx_queued,
            timer_active,
            timer_tracked,
            timer_armed: Arc::new(AtomicU64::new(earliest_armed)),
            flow_map,
            local_ports,
            free_list,
            next_slot: snap.next_slot,
            live_count,
            isn_counter: snap.isn_counter,
            last_clock_us: dst_now_us
                .or(src_clock_us)
                .or(snap.clock_base_us)
                .unwrap_or(0),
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
        })
    }

    /// Hazard B:F5.4 clone reset: eagerly resets every inherited active/connecting/closing
    /// TCP connection in this shard with `ECONNRESET` and queues `EPOLLERR | EPOLLHUP`
    /// wake events onto `actions`.
    pub fn reset_inherited_for_clone(
        &mut self,
        new_epoch: SandboxEpoch,
        actions: &mut DeferredActions,
    ) -> usize {
        let mut reset_count = 0usize;
        for idx in 0..(self.next_slot as usize) {
            let slot_gen = self.read_generation(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let h = ConnHandle::new(self.shard_id, idx as u32, slot_gen);
            let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            if hot.tcp_state().is_active_for_clone_reset() && tuple.sandbox_epoch < new_epoch.raw()
            {
                let mut meta = BufMetaRow::decode(self.buf_meta.row_bytes(idx));
                let mut timers = TimersRow::decode(self.timers.row_bytes(idx));
                self.rx_bufs[idx].clear(&mut self.extent_pool);
                meta.rx_len = 0;
                tuple.sandbox_epoch = new_epoch.raw();
                tuple.encode(self.tuples.row_bytes_mut(idx));
                self.abort_connection_locked(
                    h,
                    &tuple,
                    &mut hot,
                    &mut meta,
                    &mut timers,
                    net_errno::ECONNRESET.0,
                    actions,
                );
                reset_count += 1;
            }
        }
        reset_count
    }

    // ========================================================================
    // M8 Chained Schema Upgrades & Pre-Activation Canary Rollback
    // ========================================================================

    /// M8 Step 1 (`V1 -> V2`): O(1) additive zero-default column (`ColEcnTelemetryV2`)
    /// without rewriting any existing pages!
    pub fn upgrade_v1_to_v2(&mut self) -> Result<(), Errno> {
        if self.schema_version != NetSchemaVersion::V1 {
            return Err(Errno::EINVAL);
        }
        self.ecn_v2 = Some(ColumnStore::new_zeroed_for_rows(self.next_slot as usize));
        self.schema_version = NetSchemaVersion::V2;
        Ok(())
    }

    /// M8 Step 2 (`V2 -> V3`): Add-then-switch layout migration allocating `ColRttNsV3`
    /// and widening 32-bit us RTTs to 64-bit ns while retaining V2 intact until activation!
    pub fn upgrade_v2_to_v3(&mut self) -> Result<usize, Errno> {
        if self.schema_version != NetSchemaVersion::V2 {
            return Err(Errno::EINVAL);
        }
        let n = self.next_slot as usize;
        let mut rtt_v3 = ColumnStore::<{ RttNsV3Row::SIZE }>::with_capacity(n.max(1));
        if n > 0 {
            rtt_v3.ensure_row(n - 1);
        }
        let mut migrated = 0usize;
        for idx in 0..n {
            if (self.read_generation(idx) & 1) == 0 {
                continue;
            }
            let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let warm = SackCubicRackRow::decode(self.sack_cubic_rack.row_bytes(idx));
            let row = RttNsV3Row {
                srtt_ns: (hot.srtt_us as u64) * 1_000,
                rttvar_ns: (hot.rttvar_us as u64) * 1_000,
                min_rtt_ns: (warm.rack_min_rtt_us as u64) * 1_000,
                rto_ns: (hot.rto_us as u64) * 1_000,
            };
            row.encode(rtt_v3.row_bytes_mut(idx));
            migrated += 1;
        }
        self.rtt_ns_v3 = Some(rtt_v3);
        self.schema_version = NetSchemaVersion::V3;
        self.v3_activated = false;
        Ok(migrated)
    }

    /// Activate V3 authoritative reads (after canary validation succeeds).
    pub fn activate_v3(&mut self) -> Result<(), Errno> {
        if self.schema_version != NetSchemaVersion::V3 || self.rtt_ns_v3.is_none() {
            return Err(Errno::EINVAL);
        }
        self.v3_activated = true;
        Ok(())
    }

    /// Pre-activation canary rollback (`V3 -> V2`): drops V3 column while preserving 100% live V2 state!
    pub fn rollback_v3_to_v2(&mut self) -> Result<(), Errno> {
        if self.schema_version != NetSchemaVersion::V3 || self.v3_activated {
            return Err(Errno::EINVAL);
        }
        self.rtt_ns_v3 = None;
        self.schema_version = NetSchemaVersion::V2;
        Ok(())
    }

    pub fn read_v3_rtt_ns(&self, h: ConnHandle) -> Option<RttNsV3Row> {
        if !self.is_handle_live(h) {
            return None;
        }
        self.rtt_ns_v3
            .as_ref()
            .map(|c| RttNsV3Row::decode(c.row_bytes(h.index as usize)))
    }

    pub fn read_v2_ecn(&self, h: ConnHandle) -> Option<EcnTelemetryV2Row> {
        if !self.is_handle_live(h) {
            return None;
        }
        self.ecn_v2
            .as_ref()
            .map(|c| EcnTelemetryV2Row::decode(c.row_bytes(h.index as usize)))
    }

    pub fn allocated_bytes(&self) -> usize {
        let mut total = self.headers.allocated_bytes()
            + self.tuples.allocated_bytes()
            + self.hot.allocated_bytes()
            + self.sack_cubic_rack.allocated_bytes()
            + self.buf_meta.allocated_bytes()
            + self.timers.allocated_bytes()
            + self.opts.allocated_bytes()
            + self.stats.allocated_bytes()
            + self.flow_map.allocated_bytes();
        if let Some(v2) = &self.ecn_v2 {
            total += v2.allocated_bytes();
        }
        if let Some(v3) = &self.rtt_ns_v3 {
            total += v3.allocated_bytes();
        }
        for b in &self.rx_bufs {
            total += b.resident_bytes();
        }
        for b in &self.tx_bufs {
            total += b.resident_bytes();
        }
        total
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
