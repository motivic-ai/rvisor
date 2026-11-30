//! Columnar plain-data TCP connection table rows aligned to powers of two (`<= 4096 B`)
//! so no row ever straddles a 4 KiB page and hot steady-state packets only dirty
//! the 64-byte [`TcpHotRow`] cache line.

use crate::abi::WaitToken;
use crate::wire::ip::IpAddrBytes;

// ============================================================================
// Sequence Number Wrapping Arithmetic (RFC 9293)
// ============================================================================

#[inline]
pub const fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
pub const fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

#[inline]
pub const fn seq_gt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

#[inline]
pub const fn seq_ge(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) >= 0
}

/// Returns `true` if `seq` lies in the half-open modular interval `[start, end)`.
#[inline]
pub const fn seq_in_range(seq: u32, start: u32, end: u32) -> bool {
    seq_ge(seq, start) && seq_lt(seq, end)
}

// ============================================================================
// Generational Connection Handle & TCP FSM States
// ============================================================================

/// Generational handle to a sharded TCP socket/connection row.
///
/// Matches rvisor's object-model handle invariant: odd `generation` = live slot,
/// even `generation` = freed/retired slot. Carries `shard` so lookups route in
/// `O(1)` directly to the owning shard without any global table lock.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ConnHandle {
    pub shard: u16,
    pub index: u32,
    pub generation: u32,
}

impl ConnHandle {
    pub const INVALID: Self = Self {
        shard: u16::MAX,
        index: u32::MAX,
        generation: 0,
    };

    #[inline]
    pub const fn new(shard: u16, index: u32, generation: u32) -> Self {
        Self {
            shard,
            index,
            generation,
        }
    }

    #[inline]
    pub const fn is_valid(self) -> bool {
        (self.generation & 1) == 1 && self.index != u32::MAX
    }

    /// Derive a globally unique, immutable [`WaitToken`] (domain tag `0x54` = `'T'` in high byte).
    #[inline]
    pub const fn wait_token(self) -> WaitToken {
        let hi = ((0x54u64) << 56)
            | (((self.shard as u64) & 0xff) << 48)
            | (((self.generation as u64) & 0xffff) << 32);
        WaitToken(hi | (self.index as u64))
    }
}

/// Full 11-state TCP connection state machine (RFC 9293 + Linux `TCP_*` numbering).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum TcpState {
    #[default]
    Closed = 0,
    Listen = 1,
    SynSent = 2,
    SynReceived = 3,
    Established = 4,
    FinWait1 = 5,
    FinWait2 = 6,
    CloseWait = 7,
    Closing = 8,
    LastAck = 9,
    TimeWait = 10,
}

impl TcpState {
    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Listen,
            2 => Self::SynSent,
            3 => Self::SynReceived,
            4 => Self::Established,
            5 => Self::FinWait1,
            6 => Self::FinWait2,
            7 => Self::CloseWait,
            8 => Self::Closing,
            9 => Self::LastAck,
            10 => Self::TimeWait,
            _ => Self::Closed,
        }
    }

    /// Convert to Linux `include/net/tcp_states.h` state number used by `/proc/net/tcp` and `TCP_INFO`.
    #[inline]
    pub const fn to_linux_state(self) -> u8 {
        match self {
            Self::Established => 1,
            Self::SynSent => 2,
            Self::SynReceived => 3,
            Self::FinWait1 => 4,
            Self::FinWait2 => 5,
            Self::TimeWait => 6,
            Self::Closed => 7,
            Self::CloseWait => 8,
            Self::LastAck => 9,
            Self::Listen => 10,
            Self::Closing => 11,
        }
    }

    #[inline]
    pub const fn is_synchronized(self) -> bool {
        matches!(
            self,
            Self::Established
                | Self::FinWait1
                | Self::FinWait2
                | Self::CloseWait
                | Self::Closing
                | Self::LastAck
                | Self::TimeWait
        )
    }

    #[inline]
    pub const fn is_active_for_clone_reset(self) -> bool {
        !matches!(self, Self::Closed | Self::Listen)
    }
}

/// TCP congestion-control recovery state (matching Linux `TCP_CA_*`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum CaState {
    #[default]
    Open = 0,
    Disorder = 1,
    Cwr = 2,
    Recovery = 3,
    Loss = 4,
}

impl CaState {
    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Disorder,
            2 => Self::Cwr,
            3 => Self::Recovery,
            4 => Self::Loss,
            _ => Self::Open,
        }
    }
}

/// Selectable congestion control algorithm (`TCP_CONGESTION`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum CongestionAlgo {
    #[default]
    Cubic = 0,
    NewReno = 1,
}

impl CongestionAlgo {
    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::NewReno,
            _ => Self::Cubic,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cubic => "cubic",
            Self::NewReno => "reno",
        }
    }

    pub fn parse_name(name: &str) -> Option<Self> {
        match name.trim().trim_end_matches('\0') {
            "cubic" => Some(Self::Cubic),
            "reno" | "newreno" => Some(Self::NewReno),
            _ => None,
        }
    }
}

// ============================================================================
// Column Flags
// ============================================================================

/// Flags stored in frozen [`ConnTupleRow`] (never mutated during steady-state data transfer).
pub const TUPLE_FLAG_SACK_PERM: u16 = 1 << 0;
pub const TUPLE_FLAG_TS_ENABLED: u16 = 1 << 1;
pub const TUPLE_FLAG_WSCALE_ENABLED: u16 = 1 << 2;
pub const TUPLE_FLAG_V6ONLY: u16 = 1 << 3;
pub const TUPLE_FLAG_DEDICATED_INGRESS: u16 = 1 << 4;
pub const TUPLE_FLAG_LOOPBACK: u16 = 1 << 5;
pub const TUPLE_FLAG_ECN_NEGOTIATED: u16 = 1 << 6;
pub const TUPLE_FLAG_ACCEPTED: u16 = 1 << 7;
pub const TUPLE_FLAG_PASSIVE_OPEN: u16 = 1 << 8;
pub const TUPLE_FLAG_SYN_COOKIE_BORN: u16 = 1 << 9;

/// Flags stored in hot [`TcpHotRow`].
pub const HOT_FLAG_SHUT_RD: u8 = 1 << 0;
pub const HOT_FLAG_SHUT_WR: u8 = 1 << 1;
pub const HOT_FLAG_FIN_QUEUED: u8 = 1 << 2;
pub const HOT_FLAG_FIN_SENT: u8 = 1 << 3;
pub const HOT_FLAG_NEED_ACK: u8 = 1 << 4;
pub const HOT_FLAG_IN_RECOVERY: u8 = 1 << 5;
pub const HOT_FLAG_USER_CLOSED: u8 = 1 << 6;
pub const HOT_FLAG_APP_LIMITED: u8 = 1 << 7;

/// Secondary flags stored in [`SackCubicRackRow`].
pub const WARM_FLAG_FAST_CONV: u8 = 1 << 0;
pub const WARM_FLAG_REORDERED: u8 = 1 << 1;
pub const WARM_FLAG_TLP_IN_FLIGHT: u8 = 1 << 2;
pub const WARM_FLAG_DSACK_SEEN: u8 = 1 << 3;
pub const WARM_FLAG_PERSIST_ACTIVE: u8 = 1 << 4;
pub const WARM_FLAG_ECN_ECHO: u8 = 1 << 5;
pub const WARM_FLAG_ECN_CWR_NEEDED: u8 = 1 << 6;
pub const WARM_FLAG_SPURIOUS_RECOVERABLE: u8 = 1 << 7;

/// Per-socket option flags stored in [`TcpOptsRow`].
pub const OPT_FLAG_NODELAY: u16 = 1 << 0;
pub const OPT_FLAG_CORK: u16 = 1 << 1;
pub const OPT_FLAG_QUICKACK: u16 = 1 << 2;
pub const OPT_FLAG_KEEPALIVE: u16 = 1 << 3;
pub const OPT_FLAG_REUSEADDR: u16 = 1 << 4;
pub const OPT_FLAG_REUSEPORT: u16 = 1 << 5;
pub const OPT_FLAG_LINGER_ON: u16 = 1 << 6;
pub const OPT_FLAG_V6ONLY: u16 = 1 << 7;
pub const OPT_FLAG_BOUND: u16 = 1 << 8;
pub const OPT_FLAG_SYN_COOKIES_FORCED: u16 = 1 << 9;
/// `SO_SNDBUF` / `SO_RCVBUF` set by the application: autotuning leaves that buffer alone.
pub const OPT_FLAG_SNDBUF_LOCK: u16 = 1 << 10;
pub const OPT_FLAG_RCVBUF_LOCK: u16 = 1 << 11;

// ============================================================================
// Column 1 (64 B, frozen after handshake): Tuple & Negotiated Options
// ============================================================================

/// Frozen 64-byte connection identity and negotiated handshake parameters.
///
/// Never dirtied during steady-state data packets, keeping incremental snapshot
/// dirty-page sets focused strictly on [`TcpHotRow`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ConnTupleRow {
    pub ip_version: u8,
    pub snd_wscale: u8,
    pub rcv_wscale: u8,
    pub domain: u8, // AF_INET (2) or AF_INET6 (10)
    pub local_port: u16,
    pub remote_port: u16,
    pub local_mss: u16,
    pub remote_mss: u16,
    pub flags: u16,
    pub cc_algo: u8,
    pub ttl: u8,
    pub local_ip: [u8; 16],
    pub remote_ip: [u8; 16],
    pub sandbox_epoch: u64,
    pub listener_id: u32,
    pub iss: u32, // initial send sequence (useful for diagnostics & SYN cookies)
}

impl ConnTupleRow {
    pub const SIZE: usize = 64;

    #[inline]
    pub fn encode(&self, dst: &mut [u8]) {
        dst[0] = self.ip_version;
        dst[1] = self.snd_wscale;
        dst[2] = self.rcv_wscale;
        dst[3] = self.domain;
        dst[4..6].copy_from_slice(&self.local_port.to_le_bytes());
        dst[6..8].copy_from_slice(&self.remote_port.to_le_bytes());
        dst[8..10].copy_from_slice(&self.local_mss.to_le_bytes());
        dst[10..12].copy_from_slice(&self.remote_mss.to_le_bytes());
        dst[12..14].copy_from_slice(&self.flags.to_le_bytes());
        dst[14] = self.cc_algo;
        dst[15] = self.ttl;
        dst[16..32].copy_from_slice(&self.local_ip);
        dst[32..48].copy_from_slice(&self.remote_ip);
        dst[48..56].copy_from_slice(&self.sandbox_epoch.to_le_bytes());
        dst[56..60].copy_from_slice(&self.listener_id.to_le_bytes());
        dst[60..64].copy_from_slice(&self.iss.to_le_bytes());
    }

    #[inline]
    pub fn decode(src: &[u8]) -> Self {
        let mut local_ip = [0u8; 16];
        let mut remote_ip = [0u8; 16];
        local_ip.copy_from_slice(&src[16..32]);
        remote_ip.copy_from_slice(&src[32..48]);
        Self {
            ip_version: src[0],
            snd_wscale: src[1],
            rcv_wscale: src[2],
            domain: src[3],
            local_port: u16::from_le_bytes([src[4], src[5]]),
            remote_port: u16::from_le_bytes([src[6], src[7]]),
            local_mss: u16::from_le_bytes([src[8], src[9]]),
            remote_mss: u16::from_le_bytes([src[10], src[11]]),
            flags: u16::from_le_bytes([src[12], src[13]]),
            cc_algo: src[14],
            ttl: src[15],
            local_ip,
            remote_ip,
            sandbox_epoch: u64::from_le_bytes(src[48..56].try_into().unwrap()),
            listener_id: u32::from_le_bytes(src[56..60].try_into().unwrap()),
            iss: u32::from_le_bytes(src[60..64].try_into().unwrap()),
        }
    }

    #[inline]
    pub fn local_addr(&self) -> IpAddrBytes {
        IpAddrBytes {
            version: self.ip_version,
            bytes: self.local_ip,
        }
    }

    #[inline]
    pub fn remote_addr(&self) -> IpAddrBytes {
        IpAddrBytes {
            version: self.ip_version,
            bytes: self.remote_ip,
        }
    }
}

// ============================================================================
// Column 2 (64 B = 1 cache line, hot data path): Core TCP Sequence / Window / RTT
// ============================================================================

/// 64-byte hot TCP state column (exact single x86-64 cache line).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TcpHotRow {
    pub state: u8,
    pub flags: u8,
    pub dup_acks: u8,
    pub ca_state: u8,
    pub snd_una: u32,
    pub snd_nxt: u32,
    pub snd_wnd: u32,
    pub snd_wl1: u32,
    pub snd_wl2: u32,
    pub rcv_nxt: u32,
    pub rcv_wnd: u32,
    pub ts_recent: u32,
    pub last_ack_sent: u32,
    pub cwnd: u32,
    pub ssthresh: u32,
    pub srtt_us: u32,
    pub rttvar_us: u32,
    pub rto_us: u32,
    pub ts_offset: u32,
}

impl TcpHotRow {
    pub const SIZE: usize = 64;

    #[inline]
    pub fn encode(&self, dst: &mut [u8]) {
        dst[0] = self.state;
        dst[1] = self.flags;
        dst[2] = self.dup_acks;
        dst[3] = self.ca_state;
        dst[4..8].copy_from_slice(&self.snd_una.to_le_bytes());
        dst[8..12].copy_from_slice(&self.snd_nxt.to_le_bytes());
        dst[12..16].copy_from_slice(&self.snd_wnd.to_le_bytes());
        dst[16..20].copy_from_slice(&self.snd_wl1.to_le_bytes());
        dst[20..24].copy_from_slice(&self.snd_wl2.to_le_bytes());
        dst[24..28].copy_from_slice(&self.rcv_nxt.to_le_bytes());
        dst[28..32].copy_from_slice(&self.rcv_wnd.to_le_bytes());
        dst[32..36].copy_from_slice(&self.ts_recent.to_le_bytes());
        dst[36..40].copy_from_slice(&self.last_ack_sent.to_le_bytes());
        dst[40..44].copy_from_slice(&self.cwnd.to_le_bytes());
        dst[44..48].copy_from_slice(&self.ssthresh.to_le_bytes());
        dst[48..52].copy_from_slice(&self.srtt_us.to_le_bytes());
        dst[52..56].copy_from_slice(&self.rttvar_us.to_le_bytes());
        dst[56..60].copy_from_slice(&self.rto_us.to_le_bytes());
        dst[60..64].copy_from_slice(&self.ts_offset.to_le_bytes());
    }

    #[inline]
    pub fn decode(src: &[u8]) -> Self {
        Self {
            state: src[0],
            flags: src[1],
            dup_acks: src[2],
            ca_state: src[3],
            snd_una: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            snd_nxt: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            snd_wnd: u32::from_le_bytes(src[12..16].try_into().unwrap()),
            snd_wl1: u32::from_le_bytes(src[16..20].try_into().unwrap()),
            snd_wl2: u32::from_le_bytes(src[20..24].try_into().unwrap()),
            rcv_nxt: u32::from_le_bytes(src[24..28].try_into().unwrap()),
            rcv_wnd: u32::from_le_bytes(src[28..32].try_into().unwrap()),
            ts_recent: u32::from_le_bytes(src[32..36].try_into().unwrap()),
            last_ack_sent: u32::from_le_bytes(src[36..40].try_into().unwrap()),
            cwnd: u32::from_le_bytes(src[40..44].try_into().unwrap()),
            ssthresh: u32::from_le_bytes(src[44..48].try_into().unwrap()),
            srtt_us: u32::from_le_bytes(src[48..52].try_into().unwrap()),
            rttvar_us: u32::from_le_bytes(src[52..56].try_into().unwrap()),
            rto_us: u32::from_le_bytes(src[56..60].try_into().unwrap()),
            ts_offset: u32::from_le_bytes(src[60..64].try_into().unwrap()),
        }
    }

    #[inline]
    pub const fn tcp_state(&self) -> TcpState {
        TcpState::from_u8(self.state)
    }
}

// ============================================================================
// Column 3 (128 B, warm/loss-only): SACK, CUBIC, RACK-TLP, PLPMTUD
// ============================================================================

/// 128-byte warm column holding RFC 2018/6675 SACK, RFC 8312 CUBIC, RFC 8985 RACK-TLP,
/// and RFC 4821 PLPMTUD state. Untouched on clean in-order steady-state transfers.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SackCubicRackRow {
    pub rcv_sack_blocks: [(u32, u32); 4], // 32 B (0..32)
    pub snd_scoreboard: [(u32, u32); 4],  // 32 B (32..64)
    pub cubic_w_max: u32,                 // 64..68
    pub cubic_w_last_max: u32,            // 68..72
    pub cubic_k_us: u32,                  // 72..76
    pub cubic_origin_point: u32,          // 76..80
    pub cubic_ack_cnt: u32,               // 80..84
    pub recover_seq: u32,                 // 84..88
    pub cubic_epoch_start_us: u64,        // 88..96
    pub rack_xmit_ts_us: u64,             // 96..104
    pub rack_end_seq: u32,                // 104..108
    pub rack_min_rtt_us: u32,             // 108..112
    pub rack_reo_wnd_us: u32,             // 112..116
    pub pmtu: u32,                        // 116..120
    pub rcv_sack_count: u8,               // 120
    pub snd_scoreboard_count: u8,         // 121
    pub rto_count: u8,                    // 122
    pub warm_flags: u8,                   // 123
    pub plpmtu_probe_size: u16,           // 124..126
    pub plpmtu_state: u8,                 // 126 (0=base, 1=searching, 2=search_complete)
    pub plpmtu_probes: u8,                // 127
}

impl SackCubicRackRow {
    pub const SIZE: usize = 128;

    pub fn encode(&self, dst: &mut [u8]) {
        for (i, &(l, r)) in self.rcv_sack_blocks.iter().enumerate() {
            let off = i * 8;
            dst[off..off + 4].copy_from_slice(&l.to_le_bytes());
            dst[off + 4..off + 8].copy_from_slice(&r.to_le_bytes());
        }
        for (i, &(l, r)) in self.snd_scoreboard.iter().enumerate() {
            let off = 32 + i * 8;
            dst[off..off + 4].copy_from_slice(&l.to_le_bytes());
            dst[off + 4..off + 8].copy_from_slice(&r.to_le_bytes());
        }
        dst[64..68].copy_from_slice(&self.cubic_w_max.to_le_bytes());
        dst[68..72].copy_from_slice(&self.cubic_w_last_max.to_le_bytes());
        dst[72..76].copy_from_slice(&self.cubic_k_us.to_le_bytes());
        dst[76..80].copy_from_slice(&self.cubic_origin_point.to_le_bytes());
        dst[80..84].copy_from_slice(&self.cubic_ack_cnt.to_le_bytes());
        dst[84..88].copy_from_slice(&self.recover_seq.to_le_bytes());
        dst[88..96].copy_from_slice(&self.cubic_epoch_start_us.to_le_bytes());
        dst[96..104].copy_from_slice(&self.rack_xmit_ts_us.to_le_bytes());
        dst[104..108].copy_from_slice(&self.rack_end_seq.to_le_bytes());
        dst[108..112].copy_from_slice(&self.rack_min_rtt_us.to_le_bytes());
        dst[112..116].copy_from_slice(&self.rack_reo_wnd_us.to_le_bytes());
        dst[116..120].copy_from_slice(&self.pmtu.to_le_bytes());
        dst[120] = self.rcv_sack_count;
        dst[121] = self.snd_scoreboard_count;
        dst[122] = self.rto_count;
        dst[123] = self.warm_flags;
        dst[124..126].copy_from_slice(&self.plpmtu_probe_size.to_le_bytes());
        dst[126] = self.plpmtu_state;
        dst[127] = self.plpmtu_probes;
    }

    pub fn decode(src: &[u8]) -> Self {
        let mut rcv_sack_blocks = [(0u32, 0u32); 4];
        let mut snd_scoreboard = [(0u32, 0u32); 4];
        for (i, slot) in rcv_sack_blocks.iter_mut().enumerate() {
            let off = i * 8;
            *slot = (
                u32::from_le_bytes(src[off..off + 4].try_into().unwrap()),
                u32::from_le_bytes(src[off + 4..off + 8].try_into().unwrap()),
            );
        }
        for (i, slot) in snd_scoreboard.iter_mut().enumerate() {
            let off = 32 + i * 8;
            *slot = (
                u32::from_le_bytes(src[off..off + 4].try_into().unwrap()),
                u32::from_le_bytes(src[off + 4..off + 8].try_into().unwrap()),
            );
        }
        Self {
            rcv_sack_blocks,
            snd_scoreboard,
            cubic_w_max: u32::from_le_bytes(src[64..68].try_into().unwrap()),
            cubic_w_last_max: u32::from_le_bytes(src[68..72].try_into().unwrap()),
            cubic_k_us: u32::from_le_bytes(src[72..76].try_into().unwrap()),
            cubic_origin_point: u32::from_le_bytes(src[76..80].try_into().unwrap()),
            cubic_ack_cnt: u32::from_le_bytes(src[80..84].try_into().unwrap()),
            recover_seq: u32::from_le_bytes(src[84..88].try_into().unwrap()),
            cubic_epoch_start_us: u64::from_le_bytes(src[88..96].try_into().unwrap()),
            rack_xmit_ts_us: u64::from_le_bytes(src[96..104].try_into().unwrap()),
            rack_end_seq: u32::from_le_bytes(src[104..108].try_into().unwrap()),
            rack_min_rtt_us: u32::from_le_bytes(src[108..112].try_into().unwrap()),
            rack_reo_wnd_us: u32::from_le_bytes(src[112..116].try_into().unwrap()),
            pmtu: u32::from_le_bytes(src[116..120].try_into().unwrap()),
            rcv_sack_count: src[120],
            snd_scoreboard_count: src[121],
            rto_count: src[122],
            warm_flags: src[123],
            plpmtu_probe_size: u16::from_le_bytes([src[124], src[125]]),
            plpmtu_state: src[126],
            plpmtu_probes: src[127],
        }
    }
}

// ============================================================================
// Column 4 (32 B, warm): Buffer Metadata, Auto-Tuning & Error State
// ============================================================================

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BufMetaRow {
    pub rx_len: u32,
    pub rx_cap: u32,
    pub tx_len: u32,
    pub tx_cap: u32,
    pub max_snd_wnd: u32,
    pub rcv_auto_target: u32,
    pub last_error: i32,
    pub rcv_max_adv_edge: u32, // highest rcv_nxt + rcv_wnd ever advertised (prevents shrinking!)
}

impl BufMetaRow {
    pub const SIZE: usize = 32;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.rx_len.to_le_bytes());
        dst[4..8].copy_from_slice(&self.rx_cap.to_le_bytes());
        dst[8..12].copy_from_slice(&self.tx_len.to_le_bytes());
        dst[12..16].copy_from_slice(&self.tx_cap.to_le_bytes());
        dst[16..20].copy_from_slice(&self.max_snd_wnd.to_le_bytes());
        dst[20..24].copy_from_slice(&self.rcv_auto_target.to_le_bytes());
        dst[24..28].copy_from_slice(&self.last_error.to_le_bytes());
        dst[28..32].copy_from_slice(&self.rcv_max_adv_edge.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        Self {
            rx_len: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            rx_cap: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            tx_len: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            tx_cap: u32::from_le_bytes(src[12..16].try_into().unwrap()),
            max_snd_wnd: u32::from_le_bytes(src[16..20].try_into().unwrap()),
            rcv_auto_target: u32::from_le_bytes(src[20..24].try_into().unwrap()),
            last_error: i32::from_le_bytes(src[24..28].try_into().unwrap()),
            rcv_max_adv_edge: u32::from_le_bytes(src[28..32].try_into().unwrap()),
        }
    }
}

// ============================================================================
// Column 5 (64 B, warm): Absolute Monotonic Microsecond Timer Deadlines
// ============================================================================

/// 64-byte column of absolute monotonic microsecond timer deadlines (`0` = disarmed).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TimersRow {
    pub rto_deadline_us: u64,
    pub delack_deadline_us: u64,
    pub persist_deadline_us: u64,
    pub keepalive_deadline_us: u64,
    pub timewait_deadline_us: u64,
    pub user_timeout_start_us: u64,
    pub tlp_deadline_us: u64,
    pub last_activity_us: u64,
}

impl TimersRow {
    pub const SIZE: usize = 64;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..8].copy_from_slice(&self.rto_deadline_us.to_le_bytes());
        dst[8..16].copy_from_slice(&self.delack_deadline_us.to_le_bytes());
        dst[16..24].copy_from_slice(&self.persist_deadline_us.to_le_bytes());
        dst[24..32].copy_from_slice(&self.keepalive_deadline_us.to_le_bytes());
        dst[32..40].copy_from_slice(&self.timewait_deadline_us.to_le_bytes());
        dst[40..48].copy_from_slice(&self.user_timeout_start_us.to_le_bytes());
        dst[48..56].copy_from_slice(&self.tlp_deadline_us.to_le_bytes());
        dst[56..64].copy_from_slice(&self.last_activity_us.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        Self {
            rto_deadline_us: u64::from_le_bytes(src[0..8].try_into().unwrap()),
            delack_deadline_us: u64::from_le_bytes(src[8..16].try_into().unwrap()),
            persist_deadline_us: u64::from_le_bytes(src[16..24].try_into().unwrap()),
            keepalive_deadline_us: u64::from_le_bytes(src[24..32].try_into().unwrap()),
            timewait_deadline_us: u64::from_le_bytes(src[32..40].try_into().unwrap()),
            user_timeout_start_us: u64::from_le_bytes(src[40..48].try_into().unwrap()),
            tlp_deadline_us: u64::from_le_bytes(src[48..56].try_into().unwrap()),
            last_activity_us: u64::from_le_bytes(src[56..64].try_into().unwrap()),
        }
    }

    pub fn earliest_deadline(&self) -> Option<u64> {
        let candidates = [
            self.rto_deadline_us,
            self.delack_deadline_us,
            self.persist_deadline_us,
            self.keepalive_deadline_us,
            self.timewait_deadline_us,
            self.tlp_deadline_us,
        ];
        candidates.into_iter().filter(|&d| d > 0).min()
    }
}

// ============================================================================
// Column 6 (32 B, cold): Per-Socket Options & Keepalive/Linger Parameters
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TcpOptsRow {
    pub opt_flags: u16,
    pub maxseg_override: u16,
    pub linger_secs: u16,
    pub keepidle_secs: u16,
    pub keepintvl_secs: u16,
    pub keepcnt: u8,
    pub keepalive_probes_sent: u8,
    pub syn_retries: u8,
    pub max_retransmits: u8,
    pub persist_probes_sent: u8,
    pub unacked_data_segs: u8,
    pub user_timeout_ms: u32,
    pub defer_accept_secs: u32,
    pub rcv_auto_start_us: u32, // truncated us timestamp for auto-tuning RTT window
    pub rcv_auto_bytes: u32,
}

impl Default for TcpOptsRow {
    fn default() -> Self {
        Self {
            opt_flags: 0,
            maxseg_override: 0,
            linger_secs: 0,
            keepidle_secs: 7200,
            keepintvl_secs: 75,
            keepcnt: 9,
            keepalive_probes_sent: 0,
            syn_retries: 6,
            max_retransmits: 15,
            persist_probes_sent: 0,
            unacked_data_segs: 0,
            user_timeout_ms: 0,
            defer_accept_secs: 0,
            rcv_auto_start_us: 0,
            rcv_auto_bytes: 0,
        }
    }
}

impl TcpOptsRow {
    pub const SIZE: usize = 32;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..2].copy_from_slice(&self.opt_flags.to_le_bytes());
        dst[2..4].copy_from_slice(&self.maxseg_override.to_le_bytes());
        dst[4..6].copy_from_slice(&self.linger_secs.to_le_bytes());
        dst[6..8].copy_from_slice(&self.keepidle_secs.to_le_bytes());
        dst[8..10].copy_from_slice(&self.keepintvl_secs.to_le_bytes());
        dst[10] = self.keepcnt;
        dst[11] = self.keepalive_probes_sent;
        dst[12] = self.syn_retries;
        dst[13] = self.max_retransmits;
        dst[14] = self.persist_probes_sent;
        dst[15] = self.unacked_data_segs;
        dst[16..20].copy_from_slice(&self.user_timeout_ms.to_le_bytes());
        dst[20..24].copy_from_slice(&self.defer_accept_secs.to_le_bytes());
        dst[24..28].copy_from_slice(&self.rcv_auto_start_us.to_le_bytes());
        dst[28..32].copy_from_slice(&self.rcv_auto_bytes.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        Self {
            opt_flags: u16::from_le_bytes([src[0], src[1]]),
            maxseg_override: u16::from_le_bytes([src[2], src[3]]),
            linger_secs: u16::from_le_bytes([src[4], src[5]]),
            keepidle_secs: u16::from_le_bytes([src[6], src[7]]),
            keepintvl_secs: u16::from_le_bytes([src[8], src[9]]),
            keepcnt: src[10],
            keepalive_probes_sent: src[11],
            syn_retries: src[12],
            max_retransmits: src[13],
            persist_probes_sent: src[14],
            unacked_data_segs: src[15],
            user_timeout_ms: u32::from_le_bytes(src[16..20].try_into().unwrap()),
            defer_accept_secs: u32::from_le_bytes(src[20..24].try_into().unwrap()),
            rcv_auto_start_us: u32::from_le_bytes(src[24..28].try_into().unwrap()),
            rcv_auto_bytes: u32::from_le_bytes(src[28..32].try_into().unwrap()),
        }
    }
}

// ============================================================================
// Column 7 (32 B, cold/optional): Connection Counters
// ============================================================================

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct StatsRow {
    pub segs_in: u64,
    pub segs_out: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

impl StatsRow {
    pub const SIZE: usize = 32;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..8].copy_from_slice(&self.segs_in.to_le_bytes());
        dst[8..16].copy_from_slice(&self.segs_out.to_le_bytes());
        dst[16..24].copy_from_slice(&self.bytes_in.to_le_bytes());
        dst[24..32].copy_from_slice(&self.bytes_out.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        Self {
            segs_in: u64::from_le_bytes(src[0..8].try_into().unwrap()),
            segs_out: u64::from_le_bytes(src[8..16].try_into().unwrap()),
            bytes_in: u64::from_le_bytes(src[16..24].try_into().unwrap()),
            bytes_out: u64::from_le_bytes(src[24..32].try_into().unwrap()),
        }
    }
}

// ============================================================================
// M8 Upgrade Columns: Schema V2 (O(1) additive zero-default) & V3 (add-then-switch)
// ============================================================================

/// M8 Schema V2 additive zero-default column (16 B/row): ECN & congestion telemetry.
///
/// All-zero bytes are a valid initial state, allowing `SCHEMA_V1 -> SCHEMA_V2`
/// upgrades in O(1) without rewriting any existing connection pages.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EcnTelemetryV2Row {
    pub ecn_ce_marks: u32,
    pub ece_acks_rx: u32,
    pub cwr_sent: u32,
    pub dsack_dups: u32,
}

impl EcnTelemetryV2Row {
    pub const SIZE: usize = 16;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.ecn_ce_marks.to_le_bytes());
        dst[4..8].copy_from_slice(&self.ece_acks_rx.to_le_bytes());
        dst[8..12].copy_from_slice(&self.cwr_sent.to_le_bytes());
        dst[12..16].copy_from_slice(&self.dsack_dups.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        Self {
            ecn_ce_marks: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            ece_acks_rx: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            cwr_sent: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            dsack_dups: u32::from_le_bytes(src[12..16].try_into().unwrap()),
        }
    }
}

/// M8 Schema V3 add-then-switch layout column (32 B/row): 64-bit nanosecond RTT precision.
///
/// Written alongside V2's 32-bit microsecond RTT fields until activation so pre-activation
/// canary rollbacks (`V3 -> V2`) retain 100% live state with zero loss.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RttNsV3Row {
    pub srtt_ns: u64,
    pub rttvar_ns: u64,
    pub min_rtt_ns: u64,
    pub rto_ns: u64,
}

impl RttNsV3Row {
    pub const SIZE: usize = 32;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..8].copy_from_slice(&self.srtt_ns.to_le_bytes());
        dst[8..16].copy_from_slice(&self.rttvar_ns.to_le_bytes());
        dst[16..24].copy_from_slice(&self.min_rtt_ns.to_le_bytes());
        dst[24..32].copy_from_slice(&self.rto_ns.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        Self {
            srtt_ns: u64::from_le_bytes(src[0..8].try_into().unwrap()),
            rttvar_ns: u64::from_le_bytes(src[8..16].try_into().unwrap()),
            min_rtt_ns: u64::from_le_bytes(src[16..24].try_into().unwrap()),
            rto_ns: u64::from_le_bytes(src[24..32].try_into().unwrap()),
        }
    }
}

/// Schema versions for M8 chained upgrades and pre-activation canary rollback.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
#[repr(u32)]
pub enum NetSchemaVersion {
    #[default]
    V1 = 1,
    V2 = 2,
    V3 = 3,
}

impl NetSchemaVersion {
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::V1),
            2 => Some(Self::V2),
            3 => Some(Self::V3),
            _ => None,
        }
    }
}

/// Total V1 plain-data table bytes per connection row across Header + 7 base columns.
pub const TABLE_BYTES_PER_CONN_V1: usize = 4
    + ConnTupleRow::SIZE
    + TcpHotRow::SIZE
    + SackCubicRackRow::SIZE
    + BufMetaRow::SIZE
    + TimersRow::SIZE
    + TcpOptsRow::SIZE
    + StatsRow::SIZE;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buf::PAGE_SIZE;

    #[test]
    fn all_columns_are_power_of_two_and_round_trip() {
        for sz in [
            4,
            ConnTupleRow::SIZE,
            TcpHotRow::SIZE,
            SackCubicRackRow::SIZE,
            BufMetaRow::SIZE,
            TimersRow::SIZE,
            TcpOptsRow::SIZE,
            StatsRow::SIZE,
            EcnTelemetryV2Row::SIZE,
            RttNsV3Row::SIZE,
        ] {
            assert!(sz.is_power_of_two() && sz <= PAGE_SIZE);
        }

        let tuple = ConnTupleRow {
            ip_version: 6,
            snd_wscale: 7,
            rcv_wscale: 8,
            domain: 10,
            local_port: 8080,
            remote_port: 54321,
            local_mss: 1440,
            remote_mss: 1400,
            flags: TUPLE_FLAG_SACK_PERM | TUPLE_FLAG_TS_ENABLED,
            cc_algo: CongestionAlgo::Cubic as u8,
            ttl: 64,
            local_ip: [1; 16],
            remote_ip: [2; 16],
            sandbox_epoch: 42,
            listener_id: 9,
            iss: 0xdead_beef,
        };
        let mut b64 = [0u8; 64];
        tuple.encode(&mut b64);
        assert_eq!(ConnTupleRow::decode(&b64), tuple);

        let hot = TcpHotRow {
            state: TcpState::Established as u8,
            flags: HOT_FLAG_NEED_ACK,
            dup_acks: 2,
            ca_state: CaState::Recovery as u8,
            snd_una: 1000,
            snd_nxt: 5000,
            snd_wnd: 65536,
            snd_wl1: 2000,
            snd_wl2: 1000,
            rcv_nxt: 9000,
            rcv_wnd: 131072,
            ts_recent: 12345,
            last_ack_sent: 8000,
            cwnd: 14600,
            ssthresh: 65536,
            srtt_us: 25_000,
            rttvar_us: 5_000,
            rto_us: 200_000,
            ts_offset: 777,
        };
        hot.encode(&mut b64);
        assert_eq!(TcpHotRow::decode(&b64), hot);

        let warm = SackCubicRackRow {
            rcv_sack_blocks: [(100, 200), (300, 400), (0, 0), (0, 0)],
            snd_scoreboard: [(10, 20), (30, 40), (50, 60), (70, 80)],
            cubic_w_max: 100,
            cubic_w_last_max: 90,
            cubic_k_us: 500_000,
            cubic_origin_point: 100,
            cubic_ack_cnt: 7,
            recover_seq: 9999,
            cubic_epoch_start_us: 1_234_567,
            rack_xmit_ts_us: 9_876_543,
            rack_end_seq: 5555,
            rack_min_rtt_us: 10_000,
            rack_reo_wnd_us: 2_500,
            pmtu: 1500,
            rcv_sack_count: 2,
            snd_scoreboard_count: 4,
            rto_count: 1,
            warm_flags: WARM_FLAG_FAST_CONV | WARM_FLAG_REORDERED,
            plpmtu_probe_size: 1400,
            plpmtu_state: 1,
            plpmtu_probes: 2,
        };
        let mut b128 = [0u8; 128];
        warm.encode(&mut b128);
        assert_eq!(SackCubicRackRow::decode(&b128), warm);
    }
}
