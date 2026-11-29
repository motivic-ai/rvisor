//! Custom columnar plain-data table-backed, extent-buffered, flow-hash-sharded
//! TCP/IP prototype matching rvisor's object model (`object-model.md`).
//!
//! All state lives in fixed-width, zero-padding little-endian byte columns backed
//! by 4 KiB pages with per-page dirty bitmaps. Socket RX/TX queues are backed by
//! 4 KiB CoW `ExtentRingBuf`s. Multi-core parallelism uses independent flow-hash
//! shards with O(1) open-addressing 4-tuple demux tables and no global lock.

use std::collections::VecDeque;
use std::sync::Mutex;

use crate::extent_buf::{EXTENT_SIZE, ExtentRingBuf, ExtentRingSnapshot};
use crate::wire::{
    ChecksumMode, IPV4_HDR_LEN, IPV6_HDR_LEN, IpAddrBytes, ParsedTcpPacket, TCP_ACK, TCP_FIN,
    TCP_MIN_HDR_LEN, TCP_PSH, TCP_RST, TCP_SYN, TcpOptions, flow_hash_from_frame, parse_ip_tcp,
    write_ip_tcp,
};

/// 4 KiB column page size (matches host page size and rvisor extent granularity).
pub const PAGE_SIZE: usize = EXTENT_SIZE;

/// Generational table handle (`Handle<TcpConn>` in rvisor's object model).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct ConnHandle {
    pub index: u32,
    pub generation: u32,
}

impl ConnHandle {
    pub const INVALID: Self = Self {
        index: u32::MAX,
        generation: 0,
    };

    #[inline]
    pub const fn is_valid(self) -> bool {
        self.generation & 1 == 1
    }
}

/// TCP connection states (RFC 9293).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum TcpState {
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
}

/// Option/status flags in `ColConnTuple`.
pub const TUPLE_FLAG_SACK_PERM: u16 = 1 << 0;
pub const TUPLE_FLAG_TS_ENABLED: u16 = 1 << 1;
pub const TUPLE_FLAG_WSCALE_ENABLED: u16 = 1 << 2;
pub const TUPLE_FLAG_DUAL_STACK: u16 = 1 << 3;

/// Hot per-connection flags in `ColTcpHot`.
pub const HOT_FLAG_SHUT_RD: u8 = 1 << 0;
pub const HOT_FLAG_SHUT_WR: u8 = 1 << 1;
pub const HOT_FLAG_FIN_QUEUED: u8 = 1 << 2;
pub const HOT_FLAG_NEED_ACK: u8 = 1 << 3;
pub const HOT_FLAG_IN_RECOVERY: u8 = 1 << 4;

/// A 4 KiB-page-backed plain-data column store with per-page dirty tracking.
///
/// `ROW_SIZE` is a power of two <= 4096 so no row ever straddles a 4 KiB page.
#[derive(Clone)]
pub struct ColumnStore<const ROW_SIZE: usize> {
    bytes: Vec<u8>,
    dirty_bitmap: Vec<u64>,
    row_capacity: usize,
    live_rows: usize,
}

/// Captured dirty-page delta for one column during a stop-the-world snapshot pause.
#[derive(Clone, Debug, Default)]
pub struct DirtyColumnPages {
    pub page_indices: Vec<u32>,
    pub data: Vec<u8>,
}

impl<const ROW_SIZE: usize> ColumnStore<ROW_SIZE> {
    pub fn with_capacity(rows: usize) -> Self {
        assert!(
            ROW_SIZE.is_power_of_two() && ROW_SIZE <= PAGE_SIZE,
            "ROW_SIZE must divide 4 KiB cleanly"
        );
        let rows_per_page = PAGE_SIZE / ROW_SIZE;
        let pages = rows.div_ceil(rows_per_page).max(1);
        let words = pages.div_ceil(64);
        Self {
            bytes: vec![0u8; pages * PAGE_SIZE],
            dirty_bitmap: vec![0u64; words],
            row_capacity: pages * rows_per_page,
            live_rows: 0,
        }
    }

    pub fn ensure_row(&mut self, index: usize) {
        if index >= self.row_capacity {
            let rows_per_page = PAGE_SIZE / ROW_SIZE;
            let needed_pages = (index + 1).div_ceil(rows_per_page);
            let current_pages = self.bytes.len() / PAGE_SIZE;
            let new_pages = needed_pages.max(current_pages * 2);
            self.bytes.resize(new_pages * PAGE_SIZE, 0);
            let new_words = new_pages.div_ceil(64);
            if new_words > self.dirty_bitmap.len() {
                self.dirty_bitmap.resize(new_words, 0);
            }
            self.row_capacity = new_pages * rows_per_page;
        }
        if index + 1 > self.live_rows {
            self.live_rows = index + 1;
        }
    }

    #[inline]
    pub fn row_bytes(&self, index: usize) -> &[u8] {
        let off = index * ROW_SIZE;
        &self.bytes[off..off + ROW_SIZE]
    }

    #[inline]
    pub fn row_bytes_mut(&mut self, index: usize) -> &mut [u8] {
        let off = index * ROW_SIZE;
        let page = off / PAGE_SIZE;
        self.dirty_bitmap[page / 64] |= 1u64 << (page % 64);
        &mut self.bytes[off..off + ROW_SIZE]
    }

    #[inline]
    pub fn total_pages(&self) -> usize {
        let rows_per_page = PAGE_SIZE / ROW_SIZE;
        self.live_rows.div_ceil(rows_per_page)
    }

    pub fn dirty_page_count(&self) -> usize {
        self.dirty_bitmap
            .iter()
            .map(|w| w.count_ones() as usize)
            .sum()
    }

    pub fn clear_dirty_bits(&mut self) {
        self.dirty_bitmap.fill(0);
    }

    pub fn mark_all_dirty(&mut self) {
        let pages = self.total_pages();
        for p in 0..pages {
            self.dirty_bitmap[p / 64] |= 1u64 << (p % 64);
        }
    }

    /// Copy ONLY dirty 4 KiB pages into `out` and clear dirty bits (incremental snapshot pass).
    pub fn snapshot_dirty_pages(&mut self, out: &mut DirtyColumnPages) -> usize {
        out.page_indices.clear();
        out.data.clear();
        let dirty_count = self.dirty_page_count();
        if dirty_count == 0 {
            return 0;
        }
        out.page_indices.reserve(dirty_count);
        out.data.reserve(dirty_count * PAGE_SIZE);
        for (word_idx, word) in self.dirty_bitmap.iter_mut().enumerate() {
            let mut bits = *word;
            if bits == 0 {
                continue;
            }
            *word = 0;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                let page = word_idx * 64 + tz;
                let off = page * PAGE_SIZE;
                if off + PAGE_SIZE <= self.bytes.len() {
                    out.page_indices.push(page as u32);
                    out.data
                        .extend_from_slice(&self.bytes[off..off + PAGE_SIZE]);
                }
                bits &= bits - 1;
            }
        }
        out.page_indices.len()
    }

    /// Copy all live 4 KiB pages (cold first-snapshot baseline).
    pub fn snapshot_all_pages(&self, out: &mut Vec<u8>) -> usize {
        let pages = self.total_pages();
        let len = pages * PAGE_SIZE;
        out.clear();
        out.extend_from_slice(&self.bytes[..len]);
        pages
    }

    pub fn raw_bytes(&self) -> &[u8] {
        let len = self.total_pages() * PAGE_SIZE;
        &self.bytes[..len]
    }

    pub fn allocated_bytes(&self) -> usize {
        self.bytes.len() + self.dirty_bitmap.len() * 8
    }
}

/// Column 1 (64 B, frozen after handshake): 4-tuple, negotiated options, sandbox epoch.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ConnTupleRow {
    pub ip_version: u8,
    pub snd_wscale: u8,
    pub rcv_wscale: u8,
    pub _pad0: u8,
    pub local_port: u16,
    pub remote_port: u16,
    pub local_mss: u16,
    pub remote_mss: u16,
    pub flags: u16,
    pub _pad1: u16,
    pub local_ip: [u8; 16],
    pub remote_ip: [u8; 16],
    pub sandbox_epoch: u64,
    pub listener_idx: u32,
    pub _reserved: u32,
}

impl ConnTupleRow {
    pub const SIZE: usize = 64;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0] = self.ip_version;
        dst[1] = self.snd_wscale;
        dst[2] = self.rcv_wscale;
        dst[3] = self._pad0;
        dst[4..6].copy_from_slice(&self.local_port.to_le_bytes());
        dst[6..8].copy_from_slice(&self.remote_port.to_le_bytes());
        dst[8..10].copy_from_slice(&self.local_mss.to_le_bytes());
        dst[10..12].copy_from_slice(&self.remote_mss.to_le_bytes());
        dst[12..14].copy_from_slice(&self.flags.to_le_bytes());
        dst[14..16].copy_from_slice(&self._pad1.to_le_bytes());
        dst[16..32].copy_from_slice(&self.local_ip);
        dst[32..48].copy_from_slice(&self.remote_ip);
        dst[48..56].copy_from_slice(&self.sandbox_epoch.to_le_bytes());
        dst[56..60].copy_from_slice(&self.listener_idx.to_le_bytes());
        dst[60..64].copy_from_slice(&self._reserved.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        let mut local_ip = [0u8; 16];
        let mut remote_ip = [0u8; 16];
        local_ip.copy_from_slice(&src[16..32]);
        remote_ip.copy_from_slice(&src[32..48]);
        Self {
            ip_version: src[0],
            snd_wscale: src[1],
            rcv_wscale: src[2],
            _pad0: src[3],
            local_port: u16::from_le_bytes([src[4], src[5]]),
            remote_port: u16::from_le_bytes([src[6], src[7]]),
            local_mss: u16::from_le_bytes([src[8], src[9]]),
            remote_mss: u16::from_le_bytes([src[10], src[11]]),
            flags: u16::from_le_bytes([src[12], src[13]]),
            _pad1: u16::from_le_bytes([src[14], src[15]]),
            local_ip,
            remote_ip,
            sandbox_epoch: u64::from_le_bytes(src[48..56].try_into().unwrap()),
            listener_idx: u32::from_le_bytes(src[56..60].try_into().unwrap()),
            _reserved: u32::from_le_bytes(src[60..64].try_into().unwrap()),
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

/// Column 2 (64 B = 1 cache line, hot data path): core TCP sequence, window, RTT, cwnd.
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
}

/// Column 3 (128 B, warm/loss-only): SACK blocks, RFC 6675 scoreboard, CUBIC RFC 8312 state.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SackCubicRow {
    pub rcv_sack_blocks: [(u32, u32); 4],
    pub snd_scoreboard: [(u32, u32); 4],
    pub cubic_w_max: u32,
    pub cubic_w_last_max: u32,
    pub cubic_k_us: u32,
    pub cubic_origin_point: u32,
    pub cubic_ack_cnt: u32,
    pub recover_seq: u32,
    pub cubic_epoch_start_us: u64,
    pub rcv_sack_count: u8,
    pub snd_scoreboard_count: u8,
    pub rto_count: u8,
    pub cubic_fast_conv: u8,
    pub pmtu: u32,
    pub _reserved: [u32; 6],
}

impl SackCubicRow {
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
        dst[96] = self.rcv_sack_count;
        dst[97] = self.snd_scoreboard_count;
        dst[98] = self.rto_count;
        dst[99] = self.cubic_fast_conv;
        dst[100..104].copy_from_slice(&self.pmtu.to_le_bytes());
        for (i, &val) in self._reserved.iter().enumerate() {
            let off = 104 + i * 4;
            dst[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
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
        let mut reserved = [0u32; 6];
        for (i, slot) in reserved.iter_mut().enumerate() {
            let off = 104 + i * 4;
            *slot = u32::from_le_bytes(src[off..off + 4].try_into().unwrap());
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
            rcv_sack_count: src[96],
            snd_scoreboard_count: src[97],
            rto_count: src[98],
            cubic_fast_conv: src[99],
            pmtu: u32::from_le_bytes(src[100..104].try_into().unwrap()),
            _reserved: reserved,
        }
    }
}

/// Column 4 (32 B, warm): buffer metadata & extent-ring indices.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BufMetaRow {
    pub rx_len: u32,
    pub rx_cap: u32,
    pub tx_len: u32,
    pub tx_cap: u32,
    pub rx_extents: u32,
    pub tx_extents: u32,
    pub rx_ring_id: u32,
    pub tx_ring_id: u32,
}

impl BufMetaRow {
    pub const SIZE: usize = 32;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.rx_len.to_le_bytes());
        dst[4..8].copy_from_slice(&self.rx_cap.to_le_bytes());
        dst[8..12].copy_from_slice(&self.tx_len.to_le_bytes());
        dst[12..16].copy_from_slice(&self.tx_cap.to_le_bytes());
        dst[16..20].copy_from_slice(&self.rx_extents.to_le_bytes());
        dst[20..24].copy_from_slice(&self.tx_extents.to_le_bytes());
        dst[24..28].copy_from_slice(&self.rx_ring_id.to_le_bytes());
        dst[28..32].copy_from_slice(&self.tx_ring_id.to_le_bytes());
    }
}

/// Column 5 (32 B, warm): absolute monotonic microsecond timer deadlines.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TimersRow {
    pub rto_deadline_us: u64,
    pub delack_deadline_us: u64,
    pub keepalive_deadline_us: u64,
    pub timewait_deadline_us: u64,
}

impl TimersRow {
    pub const SIZE: usize = 32;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..8].copy_from_slice(&self.rto_deadline_us.to_le_bytes());
        dst[8..16].copy_from_slice(&self.delack_deadline_us.to_le_bytes());
        dst[16..24].copy_from_slice(&self.keepalive_deadline_us.to_le_bytes());
        dst[24..32].copy_from_slice(&self.timewait_deadline_us.to_le_bytes());
    }
}

/// Column 6 (32 B, cold/optional): connection counters.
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
}

/// Total plain-data table bytes per connection row across all 7 columns (Header + 6 data columns).
pub const TABLE_BYTES_PER_CONN: usize = 4
    + ConnTupleRow::SIZE
    + TcpHotRow::SIZE
    + SackCubicRow::SIZE
    + BufMetaRow::SIZE
    + TimersRow::SIZE
    + StatsRow::SIZE;

/// 4-tuple key for O(1) open-addressing demux lookup.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct FlowKey {
    ip_version: u8,
    local_port: u16,
    remote_port: u16,
    local_ip: [u8; 16],
    remote_ip: [u8; 16],
}

impl FlowKey {
    #[inline]
    fn hash(&self) -> u64 {
        let mut h = (self.ip_version as u64)
            | ((self.local_port as u64) << 8)
            | ((self.remote_port as u64) << 24);
        if self.ip_version == 4 {
            let a = u32::from_ne_bytes([
                self.local_ip[0],
                self.local_ip[1],
                self.local_ip[2],
                self.local_ip[3],
            ]) as u64;
            let b = u32::from_ne_bytes([
                self.remote_ip[0],
                self.remote_ip[1],
                self.remote_ip[2],
                self.remote_ip[3],
            ]) as u64;
            h ^= (a << 32) | b;
        } else {
            let a0 = u64::from_ne_bytes(self.local_ip[0..8].try_into().unwrap());
            let a1 = u64::from_ne_bytes(self.local_ip[8..16].try_into().unwrap());
            let b0 = u64::from_ne_bytes(self.remote_ip[0..8].try_into().unwrap());
            let b1 = u64::from_ne_bytes(self.remote_ip[8..16].try_into().unwrap());
            h ^= a0.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ a1 ^ b0.rotate_left(17) ^ b1;
        }
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
        h.max(1)
    }
}

#[derive(Copy, Clone)]
struct FlowEntry {
    hash: u64, // 0 = empty, 1 = tombstone
    key: FlowKey,
    handle: ConnHandle,
}

impl Default for FlowEntry {
    fn default() -> Self {
        Self {
            hash: 0,
            key: FlowKey::default(),
            handle: ConnHandle::INVALID,
        }
    }
}

/// Cache-friendly O(1) open-addressing 4-tuple hash table (no pointer chasing).
struct FlowMap {
    entries: Vec<FlowEntry>,
    len: usize,
    mask: usize,
}

impl FlowMap {
    fn with_capacity(cap: usize) -> Self {
        let size = cap.next_power_of_two().max(64);
        Self {
            entries: vec![FlowEntry::default(); size],
            len: 0,
            mask: size - 1,
        }
    }

    fn grow(&mut self) {
        let new_size = self.entries.len() * 2;
        let mut next = Self::with_capacity(new_size);
        for e in &self.entries {
            if e.hash >= 2 {
                next.insert(e.key, e.handle);
            }
        }
        *self = next;
    }

    fn insert(&mut self, key: FlowKey, handle: ConnHandle) {
        if (self.len + 1) * 10 >= self.entries.len() * 6 {
            self.grow();
        }
        let h = key.hash().max(2);
        let mut idx = (h as usize) & self.mask;
        let mut first_tombstone = None;
        loop {
            let e = &mut self.entries[idx];
            if e.hash == 0 {
                let dst = first_tombstone.unwrap_or(idx);
                self.entries[dst] = FlowEntry {
                    hash: h,
                    key,
                    handle,
                };
                self.len += 1;
                return;
            }
            if e.hash == 1 {
                if first_tombstone.is_none() {
                    first_tombstone = Some(idx);
                }
            } else if e.hash == h && e.key == key {
                e.handle = handle;
                return;
            }
            idx = (idx + 1) & self.mask;
        }
    }

    #[inline]
    fn get(&self, key: &FlowKey) -> Option<ConnHandle> {
        let h = key.hash().max(2);
        let mut idx = (h as usize) & self.mask;
        loop {
            let e = &self.entries[idx];
            if e.hash == 0 {
                return None;
            }
            if e.hash == h && e.key == *key {
                return Some(e.handle);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    fn remove(&mut self, key: &FlowKey) {
        let h = key.hash().max(2);
        let mut idx = (h as usize) & self.mask;
        loop {
            let e = &mut self.entries[idx];
            if e.hash == 0 {
                return;
            }
            if e.hash == h && e.key == *key {
                e.hash = 1;
                self.len = self.len.saturating_sub(1);
                return;
            }
            idx = (idx + 1) & self.mask;
        }
    }

    fn allocated_bytes(&self) -> usize {
        self.entries.len() * std::mem::size_of::<FlowEntry>()
    }
}

/// Snapshot output produced by one shard during stop-the-world pause.
#[derive(Default)]
pub struct ShardSnapshot {
    pub schema_epoch: u32,
    pub live_connections: usize,
    pub dirty_pages_total: usize,
    pub dirty_bytes_copied: usize,
    pub headers: DirtyColumnPages,
    pub tuples: DirtyColumnPages,
    pub hot: DirtyColumnPages,
    pub sack_cubic: DirtyColumnPages,
    pub buf_meta: DirtyColumnPages,
    pub timers: DirtyColumnPages,
    pub stats: DirtyColumnPages,
    pub extent_refs_snapshotted: usize,
    pub rx_snapshots: Vec<(u32, ExtentRingSnapshot)>,
    pub tx_snapshots: Vec<(u32, ExtentRingSnapshot)>,
}

/// Configuration for a table-backed shard.
#[derive(Copy, Clone, Debug)]
pub struct TableStackConfig {
    pub mtu: usize,
    pub checksum: ChecksumMode,
    pub default_buf_cap: usize,
    pub enable_timestamps: bool,
    pub enable_sack: bool,
    pub enable_cubic: bool,
    pub sandbox_epoch: u64,
}

impl Default for TableStackConfig {
    fn default() -> Self {
        Self {
            mtu: 1500,
            checksum: ChecksumMode::Software,
            default_buf_cap: 256 * 1024,
            enable_timestamps: true,
            enable_sack: true,
            enable_cubic: true,
            sandbox_epoch: 1,
        }
    }
}

/// One independent shard of the table-backed TCP/IP stack.
pub struct TableShard {
    pub config: TableStackConfig,
    pub headers: ColumnStore<4>,
    pub tuples: ColumnStore<{ ConnTupleRow::SIZE }>,
    pub hot: ColumnStore<{ TcpHotRow::SIZE }>,
    pub sack_cubic: ColumnStore<{ SackCubicRow::SIZE }>,
    pub buf_meta: ColumnStore<{ BufMetaRow::SIZE }>,
    pub timers: ColumnStore<{ TimersRow::SIZE }>,
    pub stats: ColumnStore<{ StatsRow::SIZE }>,
    rx_bufs: Vec<ExtentRingBuf>,
    tx_bufs: Vec<ExtentRingBuf>,
    /// Tracks which connections currently hold non-empty extent buffers (avoids scanning idle sockets on snapshot).
    non_empty_bufs: Vec<u32>,
    buf_tracked: Vec<bool>,
    flow_map: FlowMap,
    listeners: Vec<(u8, u16, ConnHandle)>,
    accept_queues: Vec<VecDeque<ConnHandle>>,
    free_list: Vec<u32>,
    next_slot: u32,
    live_count: usize,
    isn_counter: u32,
    /// Scratch buffer reused for segment serialization to eliminate per-packet allocs.
    tx_scratch: Vec<u8>,
    payload_scratch: Vec<u8>,
    /// Count of challenge ACKs sent (RFC 5961 verification).
    pub challenge_acks_sent: u64,
    /// Count of segments dropped by PAWS (RFC 7323 verification).
    pub paws_drops: u64,
    /// Count of segments processed.
    pub packets_processed: u64,
}

#[inline]
fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

#[inline]
fn seq_gt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

#[inline]
fn compute_window_scale(cap: usize) -> u8 {
    let mut shift = 0u8;
    while (65535usize << shift) < cap && shift < 14 {
        shift += 1;
    }
    shift
}

impl TableShard {
    pub fn with_capacity(cap: usize, config: TableStackConfig) -> Self {
        Self {
            config,
            headers: ColumnStore::with_capacity(cap),
            tuples: ColumnStore::with_capacity(cap),
            hot: ColumnStore::with_capacity(cap),
            sack_cubic: ColumnStore::with_capacity(cap),
            buf_meta: ColumnStore::with_capacity(cap),
            timers: ColumnStore::with_capacity(cap),
            stats: ColumnStore::with_capacity(cap),
            rx_bufs: Vec::with_capacity(cap),
            tx_bufs: Vec::with_capacity(cap),
            non_empty_bufs: Vec::new(),
            buf_tracked: Vec::with_capacity(cap),
            flow_map: FlowMap::with_capacity(cap * 2),
            listeners: Vec::new(),
            accept_queues: Vec::new(),
            free_list: Vec::new(),
            next_slot: 0,
            live_count: 0,
            isn_counter: 0x1000_0000,
            tx_scratch: Vec::with_capacity(65536),
            payload_scratch: Vec::with_capacity(65536),
            challenge_acks_sent: 0,
            paws_drops: 0,
            packets_processed: 0,
        }
    }

    pub fn live_connections(&self) -> usize {
        self.live_count
    }

    pub fn table_allocated_bytes(&self) -> usize {
        self.headers.allocated_bytes()
            + self.tuples.allocated_bytes()
            + self.hot.allocated_bytes()
            + self.sack_cubic.allocated_bytes()
            + self.buf_meta.allocated_bytes()
            + self.timers.allocated_bytes()
            + self.stats.allocated_bytes()
            + self.flow_map.allocated_bytes()
    }

    pub fn extent_resident_bytes(&self) -> usize {
        self.rx_bufs
            .iter()
            .chain(self.tx_bufs.iter())
            .map(ExtentRingBuf::resident_bytes)
            .sum()
    }

    fn alloc_slot(&mut self, buf_cap: usize) -> ConnHandle {
        let idx = if let Some(free) = self.free_list.pop() {
            free
        } else {
            let slot = self.next_slot;
            self.next_slot += 1;
            let s = slot as usize;
            self.headers.ensure_row(s);
            self.tuples.ensure_row(s);
            self.hot.ensure_row(s);
            self.sack_cubic.ensure_row(s);
            self.buf_meta.ensure_row(s);
            self.timers.ensure_row(s);
            self.stats.ensure_row(s);
            self.rx_bufs.push(ExtentRingBuf::new(buf_cap));
            self.tx_bufs.push(ExtentRingBuf::new(buf_cap));
            self.buf_tracked.push(false);
            self.accept_queues.push(VecDeque::new());
            slot
        };
        let s = idx as usize;
        let cur_gen = u32::from_le_bytes(self.headers.row_bytes(s).try_into().unwrap());
        let next_gen = if cur_gen & 1 == 0 {
            cur_gen.wrapping_add(1)
        } else {
            cur_gen.wrapping_add(2)
        };
        self.headers
            .row_bytes_mut(s)
            .copy_from_slice(&next_gen.to_le_bytes());
        self.live_count += 1;
        ConnHandle {
            index: idx,
            generation: next_gen,
        }
    }

    #[inline]
    fn resolve(&self, h: ConnHandle) -> Option<usize> {
        if !h.is_valid() {
            return None;
        }
        let s = h.index as usize;
        if s >= self.next_slot as usize {
            return None;
        }
        let cur_gen = u32::from_le_bytes(self.headers.row_bytes(s).try_into().unwrap());
        if cur_gen == h.generation {
            Some(s)
        } else {
            None
        }
    }

    fn mark_buf_non_empty(&mut self, idx: usize) {
        if !self.buf_tracked[idx] {
            self.buf_tracked[idx] = true;
            self.non_empty_bufs.push(idx as u32);
        }
    }

    fn next_isn(&mut self) -> u32 {
        self.isn_counter = self.isn_counter.wrapping_add(64_000);
        self.isn_counter
    }

    fn effective_mss(&self, ip_version: u8, ts_enabled: bool) -> u16 {
        let ip_hdr = if ip_version == 4 {
            IPV4_HDR_LEN
        } else {
            IPV6_HDR_LEN
        };
        let opt_overhead = if ts_enabled { 12 } else { 0 };
        let max_payload = self
            .config
            .mtu
            .saturating_sub(ip_hdr + TCP_MIN_HDR_LEN + opt_overhead);
        max_payload.clamp(536, 65483) as u16
    }

    /// Create a listening TCP socket with real accept backlog.
    pub fn listen(&mut self, local_ip: IpAddrBytes, local_port: u16) -> ConnHandle {
        let h = self.alloc_slot(self.config.default_buf_cap);
        let idx = h.index as usize;
        let rcv_wscale = compute_window_scale(self.config.default_buf_cap);
        let local_mss = self.effective_mss(local_ip.version, self.config.enable_timestamps);
        let mut flags = TUPLE_FLAG_WSCALE_ENABLED;
        if self.config.enable_sack {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if self.config.enable_timestamps {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        let tuple = ConnTupleRow {
            ip_version: local_ip.version,
            snd_wscale: 0,
            rcv_wscale,
            local_port,
            remote_port: 0,
            local_mss,
            remote_mss: local_mss,
            flags,
            local_ip: local_ip.bytes,
            remote_ip: [0u8; 16],
            sandbox_epoch: self.config.sandbox_epoch,
            listener_idx: u32::MAX,
            ..Default::default()
        };
        tuple.encode(self.tuples.row_bytes_mut(idx));

        let hot = TcpHotRow {
            state: TcpState::Listen as u8,
            rcv_wnd: self.config.default_buf_cap as u32,
            ..Default::default()
        };
        hot.encode(self.hot.row_bytes_mut(idx));
        self.listeners.push((local_ip.version, local_port, h));
        h
    }

    /// Pop an established connection from a listener's accept queue.
    pub fn accept(&mut self, listener: ConnHandle) -> Option<ConnHandle> {
        let idx = self.resolve(listener)?;
        self.accept_queues[idx].pop_front()
    }

    /// Initiate an active TCP connection, emitting the initial SYN packet into `tx_out`.
    pub fn connect(
        &mut self,
        local_ip: IpAddrBytes,
        local_port: u16,
        remote_ip: IpAddrBytes,
        remote_port: u16,
        now_us: u64,
        tx_out: &mut Vec<Vec<u8>>,
    ) -> ConnHandle {
        let h = self.alloc_slot(self.config.default_buf_cap);
        let idx = h.index as usize;
        let iss = self.next_isn();
        let rcv_wscale = compute_window_scale(self.config.default_buf_cap);
        let local_mss = self.effective_mss(local_ip.version, self.config.enable_timestamps);

        let mut flags = TUPLE_FLAG_WSCALE_ENABLED;
        if self.config.enable_sack {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if self.config.enable_timestamps {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }

        let tuple = ConnTupleRow {
            ip_version: local_ip.version,
            snd_wscale: 0,
            rcv_wscale,
            local_port,
            remote_port,
            local_mss,
            remote_mss: local_mss,
            flags,
            local_ip: local_ip.bytes,
            remote_ip: remote_ip.bytes,
            sandbox_epoch: self.config.sandbox_epoch,
            listener_idx: u32::MAX,
            ..Default::default()
        };
        tuple.encode(self.tuples.row_bytes_mut(idx));

        let init_cwnd = (local_mss as u32) * 10;
        let hot = TcpHotRow {
            state: TcpState::SynSent as u8,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            rcv_wnd: self.config.default_buf_cap as u32,
            cwnd: init_cwnd,
            ssthresh: u32::MAX,
            rto_us: 200_000,
            ts_offset: (now_us / 1000) as u32,
            ..Default::default()
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let sc = SackCubicRow {
            pmtu: self.config.mtu as u32,
            cubic_fast_conv: 1,
            ..Default::default()
        };
        sc.encode(self.sack_cubic.row_bytes_mut(idx));

        let key = FlowKey {
            ip_version: local_ip.version,
            local_port,
            remote_port,
            local_ip: local_ip.bytes,
            remote_ip: remote_ip.bytes,
        };
        self.flow_map.insert(key, h);

        let opts = TcpOptions {
            mss: Some(local_mss),
            window_scale: Some(rcv_wscale),
            sack_permitted: self.config.enable_sack,
            timestamp: if self.config.enable_timestamps {
                Some(((now_us / 1000) as u32, 0))
            } else {
                None
            },
            ..Default::default()
        };
        let win16 = (self.config.default_buf_cap.min(65535)) as u16;
        write_ip_tcp(
            &mut self.tx_scratch,
            &local_ip,
            &remote_ip,
            local_port,
            remote_port,
            iss,
            0,
            TCP_SYN,
            win16,
            &opts,
            &[],
            self.config.checksum,
        );
        tx_out.push(self.tx_scratch.clone());
        h
    }

    /// Directly seed an established connection row (used to construct 10k/50k connection tables cleanly).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_established(
        &mut self,
        local_ip: IpAddrBytes,
        local_port: u16,
        remote_ip: IpAddrBytes,
        remote_port: u16,
        iss: u32,
        irs: u32,
        buf_cap: usize,
    ) -> ConnHandle {
        let h = self.alloc_slot(buf_cap);
        let idx = h.index as usize;
        let wscale = compute_window_scale(buf_cap);
        let mss = self.effective_mss(local_ip.version, self.config.enable_timestamps);
        let mut flags = TUPLE_FLAG_WSCALE_ENABLED;
        if self.config.enable_sack {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        if self.config.enable_timestamps {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }
        let tuple = ConnTupleRow {
            ip_version: local_ip.version,
            snd_wscale: wscale,
            rcv_wscale: wscale,
            local_port,
            remote_port,
            local_mss: mss,
            remote_mss: mss,
            flags,
            local_ip: local_ip.bytes,
            remote_ip: remote_ip.bytes,
            sandbox_epoch: self.config.sandbox_epoch,
            listener_idx: u32::MAX,
            ..Default::default()
        };
        tuple.encode(self.tuples.row_bytes_mut(idx));

        let hot = TcpHotRow {
            state: TcpState::Established as u8,
            snd_una: iss,
            snd_nxt: iss,
            snd_wnd: buf_cap as u32,
            rcv_nxt: irs,
            rcv_wnd: buf_cap as u32,
            last_ack_sent: irs,
            cwnd: (mss as u32) * 64,
            ssthresh: u32::MAX,
            srtt_us: 100,
            rttvar_us: 50,
            rto_us: 200_000,
            ..Default::default()
        };
        hot.encode(self.hot.row_bytes_mut(idx));

        let sc = SackCubicRow {
            pmtu: self.config.mtu as u32,
            cubic_fast_conv: 1,
            ..Default::default()
        };
        sc.encode(self.sack_cubic.row_bytes_mut(idx));

        let bm = BufMetaRow {
            rx_cap: buf_cap as u32,
            tx_cap: buf_cap as u32,
            rx_ring_id: idx as u32,
            tx_ring_id: idx as u32,
            ..Default::default()
        };
        bm.encode(self.buf_meta.row_bytes_mut(idx));

        let key = FlowKey {
            ip_version: local_ip.version,
            local_port,
            remote_port,
            local_ip: local_ip.bytes,
            remote_ip: remote_ip.bytes,
        };
        self.flow_map.insert(key, h);
        h
    }

    pub fn state(&self, h: ConnHandle) -> Option<TcpState> {
        let idx = self.resolve(h)?;
        Some(TcpState::from_u8(self.hot.row_bytes(idx)[0]))
    }

    pub fn hot_row(&self, h: ConnHandle) -> Option<TcpHotRow> {
        let idx = self.resolve(h)?;
        Some(TcpHotRow::decode(self.hot.row_bytes(idx)))
    }

    pub fn send(&mut self, h: ConnHandle, data: &[u8]) -> usize {
        let Some(idx) = self.resolve(h) else {
            return 0;
        };
        let hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        if !matches!(
            TcpState::from_u8(hot.state),
            TcpState::Established | TcpState::CloseWait
        ) || (hot.flags & HOT_FLAG_SHUT_WR) != 0
        {
            return 0;
        }
        let written = self.tx_bufs[idx].write(data);
        if written > 0 {
            self.mark_buf_non_empty(idx);
        }
        written
    }

    pub fn recv(&mut self, h: ConnHandle, dst: &mut [u8]) -> usize {
        let Some(idx) = self.resolve(h) else {
            return 0;
        };
        let n = self.rx_bufs[idx].read(dst);
        if n > 0 {
            let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            let prev_wnd = hot.rcv_wnd;
            let new_wnd = self.rx_bufs[idx].available() as u32;
            hot.rcv_wnd = new_wnd;
            // Signal a window-update ACK if the receive window reopened from low/zero.
            let cap = self.rx_bufs[idx].capacity() as u32;
            if prev_wnd < cap / 2 && new_wnd >= cap / 2 {
                hot.flags |= HOT_FLAG_NEED_ACK;
            }
            hot.encode(self.hot.row_bytes_mut(idx));
        }
        n
    }

    /// Graceful transmit half-close (`shutdown(SHUT_WR)` / `close()`).
    pub fn close_write(&mut self, h: ConnHandle, now_us: u64, tx_out: &mut Vec<Vec<u8>>) {
        let Some(idx) = self.resolve(h) else {
            return;
        };
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let st = TcpState::from_u8(hot.state);
        match st {
            TcpState::Established => {
                hot.state = TcpState::FinWait1 as u8;
                hot.flags |= HOT_FLAG_SHUT_WR | HOT_FLAG_FIN_QUEUED;
                hot.encode(self.hot.row_bytes_mut(idx));
                self.emit_pending(idx, now_us, tx_out);
            }
            TcpState::CloseWait => {
                hot.state = TcpState::LastAck as u8;
                hot.flags |= HOT_FLAG_SHUT_WR | HOT_FLAG_FIN_QUEUED;
                hot.encode(self.hot.row_bytes_mut(idx));
                self.emit_pending(idx, now_us, tx_out);
            }
            _ => {}
        }
    }

    /// Receive half-close (`shutdown(SHUT_RD)` — missing in smoltcp 0.14).
    pub fn shutdown_read(&mut self, h: ConnHandle) {
        let Some(idx) = self.resolve(h) else {
            return;
        };
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        hot.flags |= HOT_FLAG_SHUT_RD;
        hot.encode(self.hot.row_bytes_mut(idx));
    }

    /// Emit pending TX segments (up to `cwnd` and `snd_wnd`) for one connection.
    pub fn poll_tx(&mut self, h: ConnHandle, now_us: u64, tx_out: &mut Vec<Vec<u8>>) -> usize {
        let Some(idx) = self.resolve(h) else {
            return 0;
        };
        self.emit_pending(idx, now_us, tx_out)
    }

    fn emit_pending(&mut self, idx: usize, now_us: u64, tx_out: &mut Vec<Vec<u8>>) -> usize {
        let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let mut emitted = 0usize;
        let mss = (tuple.remote_mss.min(tuple.local_mss) as usize).max(536);
        let ts_enabled = (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0;
        let local_ip = tuple.local_addr();
        let remote_ip = tuple.remote_addr();
        let rcv_scale = tuple.rcv_wscale;

        loop {
            let in_flight = hot.snd_nxt.wrapping_sub(hot.snd_una) as usize;
            let eff_wnd = (hot.snd_wnd.min(hot.cwnd) as usize).saturating_sub(in_flight);
            let tx_len = self.tx_bufs[idx].len();
            let unsent = tx_len.saturating_sub(in_flight);

            if unsent > 0 && eff_wnd > 0 {
                let seg_len = unsent.min(eff_wnd).min(mss);
                self.tx_bufs[idx].peek_at(in_flight, seg_len, &mut self.payload_scratch);
                let opts = if ts_enabled {
                    TcpOptions {
                        timestamp: Some(((now_us / 1000) as u32, hot.ts_recent)),
                        ..Default::default()
                    }
                } else {
                    TcpOptions::default()
                };
                let adv_win = ((hot.rcv_wnd >> rcv_scale).min(65535)) as u16;
                let mut flags = TCP_ACK;
                if seg_len == unsent {
                    flags |= TCP_PSH;
                }
                write_ip_tcp(
                    &mut self.tx_scratch,
                    &local_ip,
                    &remote_ip,
                    tuple.local_port,
                    tuple.remote_port,
                    hot.snd_nxt,
                    hot.rcv_nxt,
                    flags,
                    adv_win,
                    &opts,
                    &self.payload_scratch,
                    self.config.checksum,
                );
                tx_out.push(self.tx_scratch.clone());
                hot.snd_nxt = hot.snd_nxt.wrapping_add(seg_len as u32);
                hot.last_ack_sent = hot.rcv_nxt;
                hot.flags &= !HOT_FLAG_NEED_ACK;
                emitted += 1;
                if emitted >= 64 {
                    break;
                }
            } else if (hot.flags & HOT_FLAG_FIN_QUEUED) != 0 && unsent == 0 {
                let opts = if ts_enabled {
                    TcpOptions {
                        timestamp: Some(((now_us / 1000) as u32, hot.ts_recent)),
                        ..Default::default()
                    }
                } else {
                    TcpOptions::default()
                };
                let adv_win = ((hot.rcv_wnd >> rcv_scale).min(65535)) as u16;
                write_ip_tcp(
                    &mut self.tx_scratch,
                    &local_ip,
                    &remote_ip,
                    tuple.local_port,
                    tuple.remote_port,
                    hot.snd_nxt,
                    hot.rcv_nxt,
                    TCP_ACK | TCP_FIN,
                    adv_win,
                    &opts,
                    &[],
                    self.config.checksum,
                );
                tx_out.push(self.tx_scratch.clone());
                hot.snd_nxt = hot.snd_nxt.wrapping_add(1);
                hot.flags &= !(HOT_FLAG_FIN_QUEUED | HOT_FLAG_NEED_ACK);
                emitted += 1;
                break;
            } else if (hot.flags & HOT_FLAG_NEED_ACK) != 0 {
                hot.flags &= !HOT_FLAG_NEED_ACK;
                hot.last_ack_sent = hot.rcv_nxt;
                self.send_ack(&tuple, &hot, now_us, tx_out);
                emitted += 1;
                break;
            } else {
                break;
            }
        }

        if emitted > 0 {
            hot.encode(self.hot.row_bytes_mut(idx));
        }
        emitted
    }

    /// Process a ring RX batch of frames, coalescing cumulative ACKs once per connection
    /// at the end of the batch (mirrors NAPI / virtual-NIC ring batching & `smoltcp::poll`).
    pub fn process_batch(
        &mut self,
        now_us: u64,
        frames: &[Vec<u8>],
        tx_out: &mut Vec<Vec<u8>>,
    ) -> usize {
        let mut processed = 0usize;
        let mut ack_indices: Vec<usize> = Vec::new();
        for frame in frames {
            if let Some(ack_idx) = self.process_packet_inner(now_us, frame, tx_out, true) {
                if !ack_indices.contains(&ack_idx) {
                    ack_indices.push(ack_idx);
                }
                processed += 1;
            }
        }
        for idx in ack_indices {
            let tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
            let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
            if (hot.flags & HOT_FLAG_NEED_ACK) != 0 {
                hot.flags &= !HOT_FLAG_NEED_ACK;
                hot.last_ack_sent = hot.rcv_nxt;
                hot.encode(self.hot.row_bytes_mut(idx));
                self.send_ack(&tuple, &hot, now_us, tx_out);
            }
        }
        processed
    }

    /// Process one incoming wire IPv4/IPv6 + TCP packet, emitting any reply packets into `tx_out`.
    pub fn process_packet(&mut self, now_us: u64, frame: &[u8], tx_out: &mut Vec<Vec<u8>>) -> bool {
        self.process_packet_inner(now_us, frame, tx_out, false)
            .is_some()
    }

    fn process_packet_inner(
        &mut self,
        now_us: u64,
        frame: &[u8],
        tx_out: &mut Vec<Vec<u8>>,
        defer_ack: bool,
    ) -> Option<usize> {
        let pkt = parse_ip_tcp(frame, self.config.checksum)?;
        self.packets_processed += 1;

        let key = FlowKey {
            ip_version: pkt.dst_ip.version,
            local_port: pkt.dst_port,
            remote_port: pkt.src_port,
            local_ip: pkt.dst_ip.bytes,
            remote_ip: pkt.src_ip.bytes,
        };

        if let Some(handle) = self.flow_map.get(&key)
            && let Some(idx) = self.resolve(handle)
        {
            self.process_conn_segment(idx, now_us, &pkt, tx_out, defer_ack);
            return Some(idx);
        }

        // Check listeners for incoming SYN.
        if (pkt.flags & TCP_SYN) != 0 && (pkt.flags & TCP_ACK) == 0 {
            for &(ver, port, l_handle) in &self.listeners {
                if ver == pkt.dst_ip.version && port == pkt.dst_port {
                    self.handle_listen_syn(l_handle, now_us, &pkt, tx_out);
                    return Some(l_handle.index as usize);
                }
            }
        }
        None
    }

    fn handle_listen_syn(
        &mut self,
        listener: ConnHandle,
        now_us: u64,
        pkt: &ParsedTcpPacket<'_>,
        tx_out: &mut Vec<Vec<u8>>,
    ) {
        let Some(l_idx) = self.resolve(listener) else {
            return;
        };
        let child = self.alloc_slot(self.config.default_buf_cap);
        let c_idx = child.index as usize;
        let iss = self.next_isn();
        let rcv_wscale = compute_window_scale(self.config.default_buf_cap);
        let snd_wscale = pkt.options.window_scale.unwrap_or(0);
        let local_mss = self.effective_mss(pkt.dst_ip.version, self.config.enable_timestamps);
        let remote_mss = pkt.options.mss.unwrap_or(536).max(536);

        let mut flags = 0u16;
        if pkt.options.window_scale.is_some() {
            flags |= TUPLE_FLAG_WSCALE_ENABLED;
        }
        if self.config.enable_sack && pkt.options.sack_permitted {
            flags |= TUPLE_FLAG_SACK_PERM;
        }
        let ts_enabled = self.config.enable_timestamps && pkt.options.timestamp.is_some();
        if ts_enabled {
            flags |= TUPLE_FLAG_TS_ENABLED;
        }

        let tuple = ConnTupleRow {
            ip_version: pkt.dst_ip.version,
            snd_wscale,
            rcv_wscale,
            local_port: pkt.dst_port,
            remote_port: pkt.src_port,
            local_mss,
            remote_mss,
            flags,
            local_ip: pkt.dst_ip.bytes,
            remote_ip: pkt.src_ip.bytes,
            sandbox_epoch: self.config.sandbox_epoch,
            listener_idx: l_idx as u32,
            ..Default::default()
        };
        tuple.encode(self.tuples.row_bytes_mut(c_idx));

        let init_cwnd = (local_mss.min(remote_mss) as u32) * 10;
        let hot = TcpHotRow {
            state: TcpState::SynReceived as u8,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            snd_wnd: (pkt.window as u32) << snd_wscale,
            rcv_nxt: pkt.seq.wrapping_add(1),
            rcv_wnd: self.config.default_buf_cap as u32,
            ts_recent: pkt.options.timestamp.map(|(v, _)| v).unwrap_or(0),
            last_ack_sent: pkt.seq.wrapping_add(1),
            cwnd: init_cwnd,
            ssthresh: u32::MAX,
            rto_us: 200_000,
            ..Default::default()
        };
        hot.encode(self.hot.row_bytes_mut(c_idx));

        let key = FlowKey {
            ip_version: pkt.dst_ip.version,
            local_port: pkt.dst_port,
            remote_port: pkt.src_port,
            local_ip: pkt.dst_ip.bytes,
            remote_ip: pkt.src_ip.bytes,
        };
        self.flow_map.insert(key, child);

        let opts = TcpOptions {
            mss: Some(local_mss),
            window_scale: if (flags & TUPLE_FLAG_WSCALE_ENABLED) != 0 {
                Some(rcv_wscale)
            } else {
                None
            },
            sack_permitted: (flags & TUPLE_FLAG_SACK_PERM) != 0,
            timestamp: if ts_enabled {
                Some(((now_us / 1000) as u32, hot.ts_recent))
            } else {
                None
            },
            ..Default::default()
        };
        let win16 = (self.config.default_buf_cap.min(65535)) as u16;
        write_ip_tcp(
            &mut self.tx_scratch,
            &pkt.dst_ip,
            &pkt.src_ip,
            pkt.dst_port,
            pkt.src_port,
            iss,
            hot.rcv_nxt,
            TCP_SYN | TCP_ACK,
            win16,
            &opts,
            &[],
            self.config.checksum,
        );
        tx_out.push(self.tx_scratch.clone());
    }

    fn process_conn_segment(
        &mut self,
        idx: usize,
        now_us: u64,
        pkt: &ParsedTcpPacket<'_>,
        tx_out: &mut Vec<Vec<u8>>,
        defer_ack: bool,
    ) {
        let mut tuple = ConnTupleRow::decode(self.tuples.row_bytes(idx));
        let mut hot = TcpHotRow::decode(self.hot.row_bytes(idx));
        let st = TcpState::from_u8(hot.state);
        let ts_enabled = (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0;
        let local_ip = tuple.local_addr();
        let remote_ip = tuple.remote_addr();

        // Handle SynSent (active open & simultaneous open).
        if st == TcpState::SynSent {
            if (pkt.flags & TCP_RST) != 0 {
                if (pkt.flags & TCP_ACK) != 0 && pkt.ack == hot.snd_nxt {
                    hot.state = TcpState::Closed as u8;
                    hot.encode(self.hot.row_bytes_mut(idx));
                }
                return;
            }
            if (pkt.flags & TCP_SYN) != 0 {
                if let Some(rmss) = pkt.options.mss {
                    tuple.remote_mss = rmss.max(536);
                }
                if let Some(ws) = pkt.options.window_scale {
                    tuple.snd_wscale = ws;
                } else {
                    tuple.flags &= !TUPLE_FLAG_WSCALE_ENABLED;
                    tuple.rcv_wscale = 0;
                }
                if !pkt.options.sack_permitted {
                    tuple.flags &= !TUPLE_FLAG_SACK_PERM;
                }
                if let Some((tsval, _)) = pkt.options.timestamp {
                    hot.ts_recent = tsval;
                } else {
                    tuple.flags &= !TUPLE_FLAG_TS_ENABLED;
                }
                tuple.encode(self.tuples.row_bytes_mut(idx));
                hot.rcv_nxt = pkt.seq.wrapping_add(1);
                hot.snd_wnd = (pkt.window as u32) << tuple.snd_wscale;

                if (pkt.flags & TCP_ACK) != 0 && pkt.ack == hot.snd_nxt {
                    hot.snd_una = pkt.ack;
                    hot.state = TcpState::Established as u8;
                    hot.last_ack_sent = hot.rcv_nxt;
                    hot.encode(self.hot.row_bytes_mut(idx));
                    self.send_ack(&tuple, &hot, now_us, tx_out);
                } else if (pkt.flags & TCP_ACK) == 0 {
                    // RFC 9293 simultaneous open: SynSent + bare SYN -> SynReceived.
                    hot.state = TcpState::SynReceived as u8;
                    hot.last_ack_sent = hot.rcv_nxt;
                    hot.encode(self.hot.row_bytes_mut(idx));
                    let opts = TcpOptions {
                        mss: Some(tuple.local_mss),
                        window_scale: Some(tuple.rcv_wscale),
                        sack_permitted: (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0,
                        timestamp: if (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0 {
                            Some(((now_us / 1000) as u32, hot.ts_recent))
                        } else {
                            None
                        },
                        ..Default::default()
                    };
                    let win16 = ((hot.rcv_wnd >> tuple.rcv_wscale).min(65535)) as u16;
                    write_ip_tcp(
                        &mut self.tx_scratch,
                        &local_ip,
                        &remote_ip,
                        tuple.local_port,
                        tuple.remote_port,
                        hot.snd_una,
                        hot.rcv_nxt,
                        TCP_SYN | TCP_ACK,
                        win16,
                        &opts,
                        &[],
                        self.config.checksum,
                    );
                    tx_out.push(self.tx_scratch.clone());
                }
            }
            return;
        }

        // RFC 7323 §5 PAWS check on synchronized states (non-RST segments with timestamps).
        if ts_enabled
            && (pkt.flags & TCP_RST) == 0
            && let Some((tsval, _)) = pkt.options.timestamp
            && seq_lt(tsval, hot.ts_recent)
        {
            self.paws_drops += 1;
            self.send_ack(&tuple, &hot, now_us, tx_out);
            return;
        }

        // RFC 5961 §3.2 RST validation:
        // - Out of receive window: silently drop
        // - Exact match (seg.seq == rcv.nxt): abort connection -> Closed
        // - In-window non-exact: send Challenge ACK
        if (pkt.flags & TCP_RST) != 0 {
            let rcv_end = hot.rcv_nxt.wrapping_add(hot.rcv_wnd.max(1));
            if seq_lt(pkt.seq, hot.rcv_nxt) || seq_le(rcv_end, pkt.seq) {
                return;
            }
            if pkt.seq == hot.rcv_nxt {
                hot.state = TcpState::Closed as u8;
                hot.encode(self.hot.row_bytes_mut(idx));
                let key = FlowKey {
                    ip_version: tuple.ip_version,
                    local_port: tuple.local_port,
                    remote_port: tuple.remote_port,
                    local_ip: tuple.local_ip,
                    remote_ip: tuple.remote_ip,
                };
                self.flow_map.remove(&key);
            } else {
                self.challenge_acks_sent += 1;
                self.send_ack(&tuple, &hot, now_us, tx_out);
            }
            return;
        }

        // Update ts_recent per RFC 7323 §4.3.
        if ts_enabled && let Some((tsval, tsecr)) = pkt.options.timestamp {
            if seq_le(pkt.seq, hot.last_ack_sent) && !seq_lt(tsval, hot.ts_recent) {
                hot.ts_recent = tsval;
            }
            // RFC 7323 timestamp RTT estimation (available even on retransmits).
            if (pkt.flags & TCP_ACK) != 0 && tsecr != 0 {
                let now_ms = (now_us / 1000) as u32;
                let sample_ms = now_ms.saturating_sub(tsecr).max(1);
                let sample_us = sample_ms.saturating_mul(1000);
                if hot.srtt_us == 0 {
                    hot.srtt_us = sample_us;
                    hot.rttvar_us = sample_us / 2;
                } else {
                    let diff = hot.srtt_us.abs_diff(sample_us);
                    hot.rttvar_us = (hot.rttvar_us * 3 + diff) / 4;
                    hot.srtt_us = (hot.srtt_us * 7 + sample_us) / 8;
                }
                hot.rto_us =
                    (hot.srtt_us + (hot.rttvar_us * 4).max(10_000)).clamp(50_000, 60_000_000);
            }
        }

        // Process ACK.
        let mut ack_advanced = false;
        if (pkt.flags & TCP_ACK) != 0 {
            if st == TcpState::SynReceived && pkt.ack == hot.snd_nxt {
                hot.snd_una = pkt.ack;
                hot.state = TcpState::Established as u8;
                hot.snd_wnd = (pkt.window as u32) << tuple.snd_wscale;
                if tuple.listener_idx != u32::MAX {
                    let l_idx = tuple.listener_idx as usize;
                    let cur_gen =
                        u32::from_le_bytes(self.headers.row_bytes(idx).try_into().unwrap());
                    self.accept_queues[l_idx].push_back(ConnHandle {
                        index: idx as u32,
                        generation: cur_gen,
                    });
                }
                ack_advanced = true;
            } else if seq_gt(pkt.ack, hot.snd_una) && seq_le(pkt.ack, hot.snd_nxt) {
                let newly_acked = pkt.ack.wrapping_sub(hot.snd_una) as usize;
                let fin_acked = matches!(
                    st,
                    TcpState::FinWait1 | TcpState::Closing | TcpState::LastAck
                ) && pkt.ack == hot.snd_nxt
                    && (hot.flags & HOT_FLAG_FIN_QUEUED) == 0;
                let data_acked = if fin_acked {
                    newly_acked.saturating_sub(1)
                } else {
                    newly_acked
                };
                if data_acked > 0 {
                    self.tx_bufs[idx].consume(data_acked);
                }
                hot.snd_una = pkt.ack;
                hot.dup_acks = 0;
                hot.snd_wnd = (pkt.window as u32) << tuple.snd_wscale;
                ack_advanced = true;

                // Congestion control growth (Slow Start + CUBIC / Reno avoidance).
                let mss = tuple.remote_mss.min(tuple.local_mss) as u32;
                if hot.cwnd < hot.ssthresh {
                    hot.cwnd = hot.cwnd.saturating_add((data_acked as u32).min(mss * 2));
                } else {
                    let inc =
                        ((mss as u64 * mss as u64) / (hot.cwnd.max(mss) as u64)).max(1) as u32;
                    hot.cwnd = hot.cwnd.saturating_add(inc);
                }
                hot.cwnd = hot.cwnd.min(16 * 1024 * 1024);

                if fin_acked {
                    match st {
                        TcpState::FinWait1 => hot.state = TcpState::FinWait2 as u8,
                        TcpState::Closing => hot.state = TcpState::TimeWait as u8,
                        TcpState::LastAck => hot.state = TcpState::Closed as u8,
                        _ => {}
                    }
                }
            } else if pkt.ack == hot.snd_una
                && pkt.payload.is_empty()
                && seq_lt(hot.snd_una, hot.snd_nxt)
            {
                hot.dup_acks = hot.dup_acks.saturating_add(1);
                // SACK scoreboard update + RFC 6675 / CUBIC loss entry (touches warm SackCubic column only on loss!).
                if pkt.options.sack_count > 0 || hot.dup_acks == 3 {
                    let mut sc = SackCubicRow::decode(self.sack_cubic.row_bytes(idx));
                    if pkt.options.sack_count > 0 {
                        sc.snd_scoreboard = pkt.options.sack_blocks;
                        sc.snd_scoreboard_count = pkt.options.sack_count;
                    }
                    if hot.dup_acks == 3 && (hot.flags & HOT_FLAG_IN_RECOVERY) == 0 {
                        hot.flags |= HOT_FLAG_IN_RECOVERY;
                        let mss = (tuple.remote_mss.min(tuple.local_mss) as u32).max(536);
                        sc.cubic_w_max = hot.cwnd;
                        sc.cubic_epoch_start_us = now_us;
                        sc.recover_seq = hot.snd_nxt;
                        // CUBIC beta = 0.7 (RFC 8312).
                        let reduced = ((hot.cwnd as u64 * 7) / 10) as u32;
                        hot.ssthresh = reduced.max(mss * 2);
                        hot.cwnd = hot.ssthresh;
                    }
                    sc.encode(self.sack_cubic.row_bytes_mut(idx));
                }
            } else {
                hot.snd_wnd = (pkt.window as u32) << tuple.snd_wscale;
            }
        }

        // Process incoming payload.
        let mut need_ack = false;
        if !pkt.payload.is_empty() && (hot.flags & HOT_FLAG_SHUT_RD) == 0 {
            if pkt.seq == hot.rcv_nxt {
                let written = self.rx_bufs[idx].write(pkt.payload);
                if written > 0 {
                    self.mark_buf_non_empty(idx);
                    hot.rcv_nxt = hot.rcv_nxt.wrapping_add(written as u32);
                    hot.rcv_wnd = self.rx_bufs[idx].available() as u32;
                    need_ack = true;
                }
            } else if seq_gt(pkt.seq, hot.rcv_nxt) {
                // Out-of-order segment: record SACK block in warm SackCubic column (RFC 2018).
                if (tuple.flags & TUPLE_FLAG_SACK_PERM) != 0 {
                    let mut sc = SackCubicRow::decode(self.sack_cubic.row_bytes(idx));
                    let left = pkt.seq;
                    let right = pkt.seq.wrapping_add(pkt.payload.len() as u32);
                    // Prepend most recent block per RFC 2018 §4.
                    for i in (1..4).rev() {
                        sc.rcv_sack_blocks[i] = sc.rcv_sack_blocks[i - 1];
                    }
                    sc.rcv_sack_blocks[0] = (left, right);
                    sc.rcv_sack_count = (sc.rcv_sack_count + 1).min(4);
                    sc.encode(self.sack_cubic.row_bytes_mut(idx));
                }
                need_ack = true;
            } else {
                // Duplicate/old segment: ACK so peer advances.
                need_ack = true;
            }
        }

        // Process incoming FIN (half-close).
        if (pkt.flags & TCP_FIN) != 0
            && pkt.seq.wrapping_add(pkt.payload.len() as u32) == hot.rcv_nxt
        {
            hot.rcv_nxt = hot.rcv_nxt.wrapping_add(1);
            need_ack = true;
            match TcpState::from_u8(hot.state) {
                TcpState::Established => hot.state = TcpState::CloseWait as u8,
                TcpState::FinWait1 => hot.state = TcpState::Closing as u8,
                TcpState::FinWait2 => hot.state = TcpState::TimeWait as u8,
                _ => {}
            }
        }

        if need_ack && !defer_ack {
            hot.last_ack_sent = hot.rcv_nxt;
        } else if need_ack {
            hot.flags |= HOT_FLAG_NEED_ACK;
        }
        hot.encode(self.hot.row_bytes_mut(idx));

        let _ = ack_advanced;
        if need_ack && !defer_ack {
            self.send_ack(&tuple, &hot, now_us, tx_out);
        }
    }

    fn send_ack(
        &mut self,
        tuple: &ConnTupleRow,
        hot: &TcpHotRow,
        now_us: u64,
        tx_out: &mut Vec<Vec<u8>>,
    ) {
        let ts_enabled = (tuple.flags & TUPLE_FLAG_TS_ENABLED) != 0;
        let opts = if ts_enabled {
            TcpOptions {
                timestamp: Some(((now_us / 1000) as u32, hot.ts_recent)),
                ..Default::default()
            }
        } else {
            TcpOptions::default()
        };
        let adv_win = ((hot.rcv_wnd >> tuple.rcv_wscale).min(65535)) as u16;
        let local_ip = tuple.local_addr();
        let remote_ip = tuple.remote_addr();
        write_ip_tcp(
            &mut self.tx_scratch,
            &local_ip,
            &remote_ip,
            tuple.local_port,
            tuple.remote_port,
            hot.snd_nxt,
            hot.rcv_nxt,
            TCP_ACK,
            adv_win,
            &opts,
            &[],
            self.config.checksum,
        );
        tx_out.push(self.tx_scratch.clone());
    }

    /// Clear all column dirty bits (baseline after initial snapshot or restore).
    pub fn clear_all_dirty(&mut self) {
        self.headers.clear_dirty_bits();
        self.tuples.clear_dirty_bits();
        self.hot.clear_dirty_bits();
        self.sack_cubic.clear_dirty_bits();
        self.buf_meta.clear_dirty_bits();
        self.timers.clear_dirty_bits();
        self.stats.clear_dirty_bits();
    }

    /// Mark all live column pages dirty (models cold-boot first snapshot where 100% of pages are dirty).
    pub fn mark_all_dirty(&mut self) {
        self.headers.mark_all_dirty();
        self.tuples.mark_all_dirty();
        self.hot.mark_all_dirty();
        self.sack_cubic.mark_all_dirty();
        self.buf_meta.mark_all_dirty();
        self.timers.mark_all_dirty();
        self.stats.mark_all_dirty();
    }

    /// Touch `active_count` connections' hot column (simulating active traffic between snapshots).
    pub fn touch_hot_rows(&mut self, active_count: usize, stride: usize) {
        let total = self.next_slot as usize;
        if total == 0 || active_count == 0 {
            return;
        }
        let step = stride.max(1);
        let mut touched = 0usize;
        let mut idx = 0usize;
        while touched < active_count && idx < total {
            let mut row = TcpHotRow::decode(self.hot.row_bytes(idx));
            row.snd_una = row.snd_una.wrapping_add(1448);
            row.snd_nxt = row.snd_nxt.wrapping_add(1448);
            row.rcv_nxt = row.rcv_nxt.wrapping_add(1448);
            row.encode(self.hot.row_bytes_mut(idx));
            touched += 1;
            idx += step;
        }
    }

    /// Execute a real stop-the-world incremental snapshot pause:
    /// copies ONLY dirty 4 KiB pages across all 7 columns + zero-copy CoW snapshots of active extent buffers.
    pub fn snapshot_dirty(&mut self, out: &mut ShardSnapshot) {
        out.schema_epoch = 1;
        out.live_connections = self.live_count;
        let mut pages = 0usize;
        pages += self.headers.snapshot_dirty_pages(&mut out.headers);
        pages += self.tuples.snapshot_dirty_pages(&mut out.tuples);
        pages += self.hot.snapshot_dirty_pages(&mut out.hot);
        pages += self.sack_cubic.snapshot_dirty_pages(&mut out.sack_cubic);
        pages += self.buf_meta.snapshot_dirty_pages(&mut out.buf_meta);
        pages += self.timers.snapshot_dirty_pages(&mut out.timers);
        pages += self.stats.snapshot_dirty_pages(&mut out.stats);
        out.dirty_pages_total = pages;
        out.dirty_bytes_copied = pages * PAGE_SIZE;

        out.rx_snapshots.clear();
        out.tx_snapshots.clear();
        let mut extent_refs = 0usize;
        for &idx in &self.non_empty_bufs {
            let i = idx as usize;
            if !self.rx_bufs[i].is_empty() {
                let s = self.rx_bufs[i].snapshot_cow();
                extent_refs += s.extents.len();
                out.rx_snapshots.push((idx, s));
            }
            if !self.tx_bufs[i].is_empty() {
                let s = self.tx_bufs[i].snapshot_cow();
                extent_refs += s.extents.len();
                out.tx_snapshots.push((idx, s));
            }
        }
        out.extent_refs_snapshotted = extent_refs;
    }
}

#[repr(align(128))]
struct AlignedTableShard(Mutex<TableShard>);

/// Multi-core flow-hash-sharded table stack (`N` independent shards, zero global lock).
pub struct ShardedTableStack {
    shards: Vec<AlignedTableShard>,
}

impl ShardedTableStack {
    pub fn new(num_shards: usize, cap_per_shard: usize, config: TableStackConfig) -> Self {
        let mut shards = Vec::with_capacity(num_shards);
        for _ in 0..num_shards {
            shards.push(AlignedTableShard(Mutex::new(TableShard::with_capacity(
                cap_per_shard,
                config,
            ))));
        }
        Self { shards }
    }

    #[inline]
    pub fn num_shards(&self) -> usize {
        self.shards.len()
    }

    #[inline]
    pub fn shard_for_frame(&self, frame: &[u8]) -> usize {
        let h = flow_hash_from_frame(frame).unwrap_or(0);
        (h as usize) % self.shards.len()
    }

    #[inline]
    pub fn shard(&self, idx: usize) -> &Mutex<TableShard> {
        &self.shards[idx].0
    }
}

// ============================================================================
// M8 Schema Upgrade Prototype (Kill Criterion 3)
// ============================================================================

/// Schema v2 additive column: ECN + CE counters (16 B/row, zero-initialized default).
pub const COL_ECN_ROW_SIZE: usize = 16;

/// Schema v3 migrated hot column: upgrades 32-bit us RTT/RTO fields to 64-bit ns fields (96 B/row).
pub const COL_HOT_V3_ROW_SIZE: usize = 96;

/// Snapshot representation of a versioned table image for M8 chained upgrade evaluation.
#[derive(Clone)]
pub struct TableImageSnapshot {
    pub schema_epoch: u32,
    pub row_count: usize,
    pub headers_raw: Vec<u8>,
    pub tuples_raw: Vec<u8>,
    pub hot_v1_raw: Vec<u8>,
    pub sack_cubic_raw: Vec<u8>,
    /// Added in schema epoch 2 (zero-default: `None` means logically all zeros).
    pub ecn_v2_present: bool,
    pub ecn_v2_raw: Vec<u8>,
    /// Added in schema epoch 3 via add-then-switch (v1 column kept until activation).
    pub hot_v3_raw: Option<Vec<u8>>,
    pub v3_activated: bool,
}

impl TableImageSnapshot {
    pub fn capture_v1(shard: &TableShard) -> Self {
        Self {
            schema_epoch: 1,
            row_count: shard.next_slot as usize,
            headers_raw: shard.headers.raw_bytes().to_vec(),
            tuples_raw: shard.tuples.raw_bytes().to_vec(),
            hot_v1_raw: shard.hot.raw_bytes().to_vec(),
            sack_cubic_raw: shard.sack_cubic.raw_bytes().to_vec(),
            ecn_v2_present: false,
            ecn_v2_raw: Vec::new(),
            hot_v3_raw: None,
            v3_activated: false,
        }
    }

    /// M8 Step 1->2 (additive column): zero-default column requires O(1) metadata registration,
    /// touching ZERO existing column pages.
    pub fn upgrade_v1_to_v2_additive(&mut self) {
        assert_eq!(self.schema_epoch, 1);
        self.ecn_v2_present = true;
        // Zero-backed virtual pages: no byte copy of existing columns!
        self.schema_epoch = 2;
    }

    /// M8 Step 2->3 (add-then-switch layout change): populates new 96-byte `hot_v3_raw` column
    /// (converting 32-bit us RTT/RTO -> 64-bit ns) while keeping `hot_v1_raw` intact so a
    /// canary can safely roll back before activation.
    pub fn upgrade_v2_to_v3_add_then_switch(&mut self) {
        assert_eq!(self.schema_epoch, 2);
        let rows = self.row_count;
        let mut v3 = vec![0u8; rows * COL_HOT_V3_ROW_SIZE];
        for r in 0..rows {
            let src = &self.hot_v1_raw[r * TcpHotRow::SIZE..(r + 1) * TcpHotRow::SIZE];
            let dst = &mut v3[r * COL_HOT_V3_ROW_SIZE..(r + 1) * COL_HOT_V3_ROW_SIZE];
            // Copy first 48 bytes identically (state..ssthresh).
            dst[0..48].copy_from_slice(&src[0..48]);
            // Widen srtt_us, rttvar_us, rto_us -> u64 nanoseconds.
            let srtt_ns = (u32::from_le_bytes(src[48..52].try_into().unwrap()) as u64) * 1000;
            let rttvar_ns = (u32::from_le_bytes(src[52..56].try_into().unwrap()) as u64) * 1000;
            let rto_ns = (u32::from_le_bytes(src[56..60].try_into().unwrap()) as u64) * 1000;
            let ts_offset = u32::from_le_bytes(src[60..64].try_into().unwrap());
            dst[48..56].copy_from_slice(&srtt_ns.to_le_bytes());
            dst[56..64].copy_from_slice(&rttvar_ns.to_le_bytes());
            dst[64..72].copy_from_slice(&rto_ns.to_le_bytes());
            dst[72..76].copy_from_slice(&ts_offset.to_le_bytes());
        }
        self.hot_v3_raw = Some(v3);
        self.schema_epoch = 3;
    }

    /// Canary rollback prior to v3 activation: drop v3 column and resume on untouched v2 layout.
    pub fn rollback_v3_to_v2(&mut self) {
        assert!(!self.v3_activated, "cannot roll back after activation");
        self.hot_v3_raw = None;
        self.schema_epoch = 2;
    }
}
