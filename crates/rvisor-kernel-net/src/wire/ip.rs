//! IPv4 (RFC 791) and IPv6 (RFC 8200) wire headers, fixed-width [`IpAddrBytes`],
//! dual-stack RFC 3493 IPv4-mapped IPv6 helpers, RSS 4-tuple flow hashing, and
//! bounded IPv4 fragment reassembly.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::wire::checksum::ipv4_header_checksum;
use crate::wire::nic::ChecksumMode;

/// IP protocol numbers (`IANA`).
pub const IP_PROTO_ICMP: u8 = 1;
pub const IP_PROTO_TCP: u8 = 6;
pub const IP_PROTO_UDP: u8 = 17;
pub const IP_PROTO_ICMPV6: u8 = 58;

/// IPv6 extension header Next Header values skipped during L3 parsing.
const IPV6_EXT_HOP_BY_HOP: u8 = 0;
const IPV6_EXT_ROUTING: u8 = 43;
const IPV6_EXT_FRAGMENT: u8 = 44;
const IPV6_EXT_DEST_OPTS: u8 = 60;

/// Minimum IPv4 header length in bytes.
pub const IPV4_HDR_LEN: usize = 20;
/// Fixed IPv6 header length in bytes.
pub const IPV6_HDR_LEN: usize = 40;

/// IPv4 Don't Fragment flag bit in the flags+frag_off 16-bit word.
pub const IPV4_FLAG_DF: u16 = 0x4000;
/// IPv4 More Fragments flag bit in the flags+frag_off 16-bit word.
pub const IPV4_FLAG_MF: u16 = 0x2000;
/// Mask for 13-bit IPv4 fragment offset (in 8-byte units).
pub const IPV4_FRAG_OFFSET_MASK: u16 = 0x1fff;

/// Default IPv4 fragment reassembly timeout (30 seconds, RFC 791 / Linux `ipfrag_time`).
pub const DEFAULT_FRAG_TIMEOUT_US: u64 = 30_000_000;
/// Default cap on concurrent in-flight IPv4 reassembly contexts.
pub const DEFAULT_MAX_REASSEMBLY_CONTEXTS: usize = 256;
/// Default total memory cap for buffered IPv4 fragments (4 MiB).
pub const DEFAULT_MAX_REASSEMBLY_BYTES: usize = 4 * 1024 * 1024;

/// Fixed 16-byte plain-data IP address (IPv4 stores octets in `bytes[0..4]` when `version == 4`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct IpAddrBytes {
    pub version: u8,
    pub bytes: [u8; 16],
}

impl IpAddrBytes {
    pub const UNSPEC_V4: Self = Self::v4(0, 0, 0, 0);
    pub const UNSPEC_V6: Self = Self::v6([0; 16]);
    pub const LOOPBACK_V4: Self = Self::v4(127, 0, 0, 1);
    pub const LOOPBACK_V6: Self = Self::v6([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);

    #[inline]
    pub const fn v4(a: u8, b: u8, c: u8, d: u8) -> Self {
        let mut bytes = [0u8; 16];
        bytes[0] = a;
        bytes[1] = b;
        bytes[2] = c;
        bytes[3] = d;
        Self { version: 4, bytes }
    }

    #[inline]
    pub const fn from_v4(addr: Ipv4Addr) -> Self {
        let o = addr.octets();
        Self::v4(o[0], o[1], o[2], o[3])
    }

    #[inline]
    pub const fn v6(bytes: [u8; 16]) -> Self {
        Self { version: 6, bytes }
    }

    #[inline]
    pub const fn from_v6(addr: Ipv6Addr) -> Self {
        Self::v6(addr.octets())
    }

    #[inline]
    pub const fn from_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::from_v4(v4),
            IpAddr::V6(v6) => Self::from_v6(v6),
        }
    }

    #[inline]
    pub const fn to_ip(self) -> IpAddr {
        if self.version == 4 {
            IpAddr::V4(Ipv4Addr::new(
                self.bytes[0],
                self.bytes[1],
                self.bytes[2],
                self.bytes[3],
            ))
        } else {
            IpAddr::V6(Ipv6Addr::from_bits(u128::from_be_bytes(self.bytes)))
        }
    }

    #[inline]
    pub const fn v4_octets(&self) -> [u8; 4] {
        [self.bytes[0], self.bytes[1], self.bytes[2], self.bytes[3]]
    }

    #[inline]
    pub const fn to_v4(&self) -> Option<Ipv4Addr> {
        if self.version == 4 {
            Some(Ipv4Addr::new(
                self.bytes[0],
                self.bytes[1],
                self.bytes[2],
                self.bytes[3],
            ))
        } else {
            self.to_v4_mapped()
        }
    }

    #[inline]
    pub const fn is_unspecified(&self) -> bool {
        if self.version == 4 {
            self.bytes[0] == 0 && self.bytes[1] == 0 && self.bytes[2] == 0 && self.bytes[3] == 0
        } else {
            u128::from_be_bytes(self.bytes) == 0
        }
    }

    #[inline]
    pub const fn is_loopback(&self) -> bool {
        if self.version == 4 {
            self.bytes[0] == 127
        } else {
            u128::from_be_bytes(self.bytes) == 1
        }
    }

    /// Returns `true` if this address is multicast, IPv4 broadcast (`255.255.255.255`), or unspecified.
    #[inline]
    pub const fn is_non_unicast(&self) -> bool {
        if self.version == 4 {
            let b0 = self.bytes[0];
            let all_zero =
                b0 == 0 && self.bytes[1] == 0 && self.bytes[2] == 0 && self.bytes[3] == 0;
            let broadcast =
                b0 == 255 && self.bytes[1] == 255 && self.bytes[2] == 255 && self.bytes[3] == 255;
            let multicast = (b0 & 0xf0) == 0xe0;
            all_zero || broadcast || multicast
        } else {
            let multicast = self.bytes[0] == 0xff;
            let unspec = u128::from_be_bytes(self.bytes) == 0;
            multicast || unspec
        }
    }

    /// Returns `Some(ipv4)` if this is an RFC 4291 IPv4-mapped IPv6 address (`::ffff:a.b.c.d`).
    #[inline]
    pub const fn to_v4_mapped(&self) -> Option<Ipv4Addr> {
        if self.version != 6 {
            return None;
        }
        if self.bytes[0] == 0
            && self.bytes[1] == 0
            && self.bytes[2] == 0
            && self.bytes[3] == 0
            && self.bytes[4] == 0
            && self.bytes[5] == 0
            && self.bytes[6] == 0
            && self.bytes[7] == 0
            && self.bytes[8] == 0
            && self.bytes[9] == 0
            && self.bytes[10] == 0xff
            && self.bytes[11] == 0xff
        {
            Some(Ipv4Addr::new(
                self.bytes[12],
                self.bytes[13],
                self.bytes[14],
                self.bytes[15],
            ))
        } else {
            None
        }
    }

    /// Convert an IPv4 address into its RFC 4291 IPv4-mapped IPv6 form (`::ffff:a.b.c.d`).
    #[inline]
    pub const fn to_ipv6_mapped(v4: Ipv4Addr) -> Self {
        let o = v4.octets();
        Self::v6([
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, o[0], o[1], o[2], o[3],
        ])
    }
}

/// Parsed L3 IPv4 or IPv6 header with zero-copy payload slice.
#[derive(Copy, Clone, Debug)]
pub struct ParsedIpPacket<'a> {
    pub version: u8,
    pub src_ip: IpAddrBytes,
    pub dst_ip: IpAddrBytes,
    pub protocol: u8,
    pub ttl: u8,
    pub dscp_ecn: u8,
    pub ipv4_id: u16,
    pub dont_fragment: bool,
    pub more_fragments: bool,
    pub frag_offset_bytes: u16,
    pub header_len: usize,
    pub payload: &'a [u8],
}

/// Parse an IPv4 or IPv6 packet header and return a zero-copy view of its L4 payload.
#[inline]
pub fn parse_ip_packet<'a>(frame: &'a [u8], csum: ChecksumMode) -> Option<ParsedIpPacket<'a>> {
    if frame.is_empty() {
        return None;
    }
    match frame[0] >> 4 {
        4 => parse_ipv4(frame, csum),
        6 => parse_ipv6(frame),
        _ => None,
    }
}

#[inline]
pub fn parse_ipv4<'a>(frame: &'a [u8], csum: ChecksumMode) -> Option<ParsedIpPacket<'a>> {
    if frame.len() < IPV4_HDR_LEN {
        return None;
    }
    let ihl = ((frame[0] & 0x0f) as usize) * 4;
    if ihl < IPV4_HDR_LEN || frame.len() < ihl {
        return None;
    }
    let total_len = u16::from_be_bytes([frame[2], frame[3]]) as usize;
    // Support GSO frames where IP total_len == 0 signals full frame length > 65535.
    let end = if total_len == 0 {
        frame.len()
    } else if total_len < ihl || total_len > frame.len() {
        return None;
    } else {
        total_len
    };
    if csum == ChecksumMode::Software && ipv4_header_checksum(&frame[..ihl]) != 0 {
        return None;
    }
    let id = u16::from_be_bytes([frame[4], frame[5]]);
    let flags_frag = u16::from_be_bytes([frame[6], frame[7]]);
    let dont_fragment = (flags_frag & IPV4_FLAG_DF) != 0;
    let more_fragments = (flags_frag & IPV4_FLAG_MF) != 0;
    let frag_offset_bytes = (flags_frag & IPV4_FRAG_OFFSET_MASK) * 8;
    let ttl = frame[8];
    let protocol = frame[9];
    let src_ip = IpAddrBytes::v4(frame[12], frame[13], frame[14], frame[15]);
    let dst_ip = IpAddrBytes::v4(frame[16], frame[17], frame[18], frame[19]);
    Some(ParsedIpPacket {
        version: 4,
        src_ip,
        dst_ip,
        protocol,
        ttl,
        dscp_ecn: frame[1],
        ipv4_id: id,
        dont_fragment,
        more_fragments,
        frag_offset_bytes,
        header_len: ihl,
        payload: &frame[ihl..end],
    })
}

#[inline]
pub fn parse_ipv6<'a>(frame: &'a [u8]) -> Option<ParsedIpPacket<'a>> {
    if frame.len() < IPV6_HDR_LEN {
        return None;
    }
    let payload_len = u16::from_be_bytes([frame[4], frame[5]]) as usize;
    let end = if payload_len == 0 && frame.len() > IPV6_HDR_LEN {
        frame.len()
    } else if IPV6_HDR_LEN + payload_len > frame.len() {
        return None;
    } else {
        IPV6_HDR_LEN + payload_len
    };
    let dscp_ecn = ((frame[0] & 0x0f) << 4) | (frame[1] >> 4);
    let mut next_hdr = frame[6];
    let ttl = frame[7];
    let mut src = [0u8; 16];
    let mut dst = [0u8; 16];
    src.copy_from_slice(&frame[8..24]);
    dst.copy_from_slice(&frame[24..40]);

    let mut off = IPV6_HDR_LEN;
    // Skip standard IPv6 extension headers (bounded to prevent malicious loops).
    for _ in 0..8 {
        match next_hdr {
            IPV6_EXT_HOP_BY_HOP | IPV6_EXT_ROUTING | IPV6_EXT_DEST_OPTS => {
                if off + 2 > end {
                    return None;
                }
                let nh = frame[off];
                let ext_len = ((frame[off + 1] as usize) + 1) * 8;
                if off + ext_len > end {
                    return None;
                }
                next_hdr = nh;
                off += ext_len;
            }
            IPV6_EXT_FRAGMENT => {
                // Fragment header is 8 bytes; if non-fragmented (offset=0, M=0), advance.
                if off + 8 > end {
                    return None;
                }
                let nh = frame[off];
                let frag_field = u16::from_be_bytes([frame[off + 2], frame[off + 3]]);
                let frag_off = frag_field & 0xfff8;
                let mf = (frag_field & 1) != 0;
                if frag_off != 0 || mf {
                    return None;
                }
                next_hdr = nh;
                off += 8;
            }
            _ => break,
        }
    }

    Some(ParsedIpPacket {
        version: 6,
        src_ip: IpAddrBytes::v6(src),
        dst_ip: IpAddrBytes::v6(dst),
        protocol: next_hdr,
        ttl,
        dscp_ecn,
        ipv4_id: 0,
        dont_fragment: true,
        more_fragments: false,
        frag_offset_bytes: 0,
        header_len: off,
        payload: &frame[off..end],
    })
}

/// Write a 20-byte IPv4 header directly into `dst[..20]`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn write_ipv4_header(
    dst: &mut [u8],
    src_ip: &IpAddrBytes,
    dst_ip: &IpAddrBytes,
    protocol: u8,
    total_len: usize,
    id: u16,
    dont_fragment: bool,
    ttl: u8,
    dscp_ecn: u8,
    csum: ChecksumMode,
) {
    dst[0] = 0x45;
    dst[1] = dscp_ecn;
    let len_field = u16::try_from(total_len).unwrap_or(0);
    dst[2..4].copy_from_slice(&len_field.to_be_bytes());
    dst[4..6].copy_from_slice(&id.to_be_bytes());
    let flags: u16 = if dont_fragment { IPV4_FLAG_DF } else { 0 };
    dst[6..8].copy_from_slice(&flags.to_be_bytes());
    dst[8] = if ttl == 0 { 64 } else { ttl };
    dst[9] = protocol;
    dst[10] = 0;
    dst[11] = 0;
    dst[12..16].copy_from_slice(&src_ip.bytes[..4]);
    dst[16..20].copy_from_slice(&dst_ip.bytes[..4]);
    if csum == ChecksumMode::Software {
        let h = ipv4_header_checksum(&dst[..IPV4_HDR_LEN]);
        dst[10..12].copy_from_slice(&h.to_be_bytes());
    }
}

/// Write a 40-byte IPv6 header directly into `dst[..40]`.
#[inline]
pub fn write_ipv6_header(
    dst: &mut [u8],
    src_ip: &IpAddrBytes,
    dst_ip: &IpAddrBytes,
    next_header: u8,
    payload_len: usize,
    hop_limit: u8,
    dscp_ecn: u8,
) {
    dst[0] = 0x60 | (dscp_ecn >> 4);
    dst[1] = dscp_ecn << 4;
    dst[2] = 0;
    dst[3] = 0;
    let len_field = u16::try_from(payload_len).unwrap_or(0);
    dst[4..6].copy_from_slice(&len_field.to_be_bytes());
    dst[6] = next_header;
    dst[7] = if hop_limit == 0 { 64 } else { hop_limit };
    dst[8..24].copy_from_slice(&src_ip.bytes);
    dst[24..40].copy_from_slice(&dst_ip.bytes);
}

/// Symmetric 4-tuple RSS flow hash so both directions of a flow steer to the same shard.
#[inline]
pub fn flow_hash_from_frame(frame: &[u8]) -> Option<u64> {
    if frame.is_empty() {
        return None;
    }
    let version = frame[0] >> 4;
    let (a, b, ports_off) = match version {
        4 => {
            if frame.len() < IPV4_HDR_LEN + 4 {
                return None;
            }
            let ihl = ((frame[0] & 0x0f) as usize) * 4;
            if frame.len() < ihl + 4 {
                return None;
            }
            let s = u32::from_be_bytes([frame[12], frame[13], frame[14], frame[15]]) as u64;
            let d = u32::from_be_bytes([frame[16], frame[17], frame[18], frame[19]]) as u64;
            (s, d, ihl)
        }
        6 => {
            if frame.len() < IPV6_HDR_LEN + 4 {
                return None;
            }
            let s = u64::from_be_bytes([
                frame[8], frame[9], frame[10], frame[11], frame[12], frame[13], frame[14],
                frame[15],
            ]) ^ u64::from_be_bytes([
                frame[16], frame[17], frame[18], frame[19], frame[20], frame[21], frame[22],
                frame[23],
            ]);
            let d = u64::from_be_bytes([
                frame[24], frame[25], frame[26], frame[27], frame[28], frame[29], frame[30],
                frame[31],
            ]) ^ u64::from_be_bytes([
                frame[32], frame[33], frame[34], frame[35], frame[36], frame[37], frame[38],
                frame[39],
            ]);
            (s, d, IPV6_HDR_LEN)
        }
        _ => return None,
    };
    let sp = u16::from_be_bytes([frame[ports_off], frame[ports_off + 1]]) as u64;
    let dp = u16::from_be_bytes([frame[ports_off + 2], frame[ports_off + 3]]) as u64;
    Some(symmetric_tuple_hash(a, b, sp, dp))
}

/// Compute the symmetric flow hash from already-decoded endpoints.
#[inline]
pub fn flow_hash_from_tuple(
    src: &IpAddrBytes,
    dst: &IpAddrBytes,
    src_port: u16,
    dst_port: u16,
) -> u64 {
    let (a, b) = if src.version == 4 {
        let s = u32::from_be_bytes(src.v4_octets()) as u64;
        let d = u32::from_be_bytes(dst.v4_octets()) as u64;
        (s, d)
    } else {
        let s = u64::from_be_bytes(src.bytes[0..8].try_into().unwrap())
            ^ u64::from_be_bytes(src.bytes[8..16].try_into().unwrap());
        let d = u64::from_be_bytes(dst.bytes[0..8].try_into().unwrap())
            ^ u64::from_be_bytes(dst.bytes[8..16].try_into().unwrap());
        (s, d)
    };
    symmetric_tuple_hash(a, b, src_port as u64, dst_port as u64)
}

#[inline]
fn symmetric_tuple_hash(a: u64, b: u64, sp: u64, dp: u64) -> u64 {
    let ip_mix = (a ^ b).wrapping_add(a.wrapping_add(b));
    let port_mix = (sp ^ dp) | ((sp.wrapping_add(dp)) << 16);
    let mut h = ip_mix ^ port_mix.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    h
}

// ============================================================================
// Bounded IPv4 Fragment Reassembly Table (RFC 791 / RFC 815)
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct FragKey {
    src: [u8; 4],
    dst: [u8; 4],
    id: u16,
    proto: u8,
}

#[derive(Clone, Debug)]
struct FragContext {
    first_hdr: Vec<u8>,
    /// Sorted, non-overlapping received intervals `(offset, data)`.
    chunks: Vec<(usize, Vec<u8>)>,
    total_payload_len: Option<usize>,
    created_us: u64,
    buffered_bytes: usize,
}

/// Bounded IPv4 fragment reassembler with per-context timeout and memory budget.
#[derive(Clone, Debug)]
pub struct Ipv4Reassembler {
    contexts: HashMap<FragKey, FragContext>,
    total_buffered_bytes: usize,
    max_contexts: usize,
    max_bytes: usize,
    timeout_us: u64,
}

/// Default maximum number of buffered fragments per in-flight IPv4 reassembly context.
pub const MAX_FRAGS_PER_PACKET: usize = 64;

impl Default for Ipv4Reassembler {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_REASSEMBLY_CONTEXTS,
            DEFAULT_MAX_REASSEMBLY_BYTES,
            DEFAULT_FRAG_TIMEOUT_US,
        )
    }
}

impl Ipv4Reassembler {
    pub fn new(max_contexts: usize, max_bytes: usize, timeout_us: u64) -> Self {
        Self {
            contexts: HashMap::new(),
            total_buffered_bytes: 0,
            max_contexts,
            max_bytes,
            timeout_us,
        }
    }

    pub fn active_contexts(&self) -> usize {
        self.contexts.len()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.total_buffered_bytes
    }

    /// Earliest expiry timestamp across buffered IPv4 fragment reassembly contexts.
    pub fn next_expiry_us(&self) -> Option<u64> {
        let timeout = self.timeout_us;
        self.contexts
            .values()
            .map(|ctx| ctx.created_us.saturating_add(timeout))
            .min()
    }

    /// Evict expired reassembly contexts.
    pub fn expire(&mut self, now_us: u64) -> usize {
        let timeout = self.timeout_us;
        let mut evicted = 0usize;
        let mut freed_bytes = 0usize;
        self.contexts.retain(|_, ctx| {
            if now_us.saturating_sub(ctx.created_us) >= timeout {
                evicted += 1;
                freed_bytes += ctx.buffered_bytes;
                false
            } else {
                true
            }
        });
        self.total_buffered_bytes = self.total_buffered_bytes.saturating_sub(freed_bytes);
        evicted
    }

    /// Feed a fragmented IPv4 packet (`more_fragments || frag_offset_bytes > 0`).
    ///
    /// Returns `Some(reassembled_ipv4_packet)` once all fragments arrive cleanly.
    pub fn insert(
        &mut self,
        frame: &[u8],
        parsed: &ParsedIpPacket<'_>,
        now_us: u64,
    ) -> Option<Vec<u8>> {
        if parsed.version != 4 || (!parsed.more_fragments && parsed.frag_offset_bytes == 0) {
            return None;
        }
        // RFC 791: non-final fragments must be a multiple of 8 bytes and non-empty.
        if parsed.more_fragments
            && (parsed.payload.is_empty() || !parsed.payload.len().is_multiple_of(8))
        {
            return None;
        }
        let frag_off = parsed.frag_offset_bytes as usize;
        let frag_end = frag_off.checked_add(parsed.payload.len())?;
        // An IPv4 packet's total length (header + payload) cannot exceed 65,535 bytes (RFC 791).
        let min_hdr_len = if frag_off == 0 {
            parsed.header_len
        } else {
            IPV4_HDR_LEN
        };
        if min_hdr_len.checked_add(frag_end)? > 65_535 {
            return None;
        }

        let initial_hdr_bytes = if frag_off == 0 { parsed.header_len } else { 0 };
        let initial_needed = parsed.payload.len().checked_add(initial_hdr_bytes)?;

        // Sweep stale entries if nearing limits.
        if self.contexts.len() >= self.max_contexts
            || self.total_buffered_bytes + initial_needed > self.max_bytes
        {
            self.expire(now_us);
        }

        let key = FragKey {
            src: parsed.src_ip.v4_octets(),
            dst: parsed.dst_ip.v4_octets(),
            id: parsed.ipv4_id,
            proto: parsed.protocol,
        };

        if !self.contexts.contains_key(&key) {
            if self.contexts.len() >= self.max_contexts
                || self.total_buffered_bytes + initial_needed > self.max_bytes
            {
                return None;
            }
            self.contexts.insert(
                key,
                FragContext {
                    first_hdr: Vec::new(),
                    chunks: Vec::new(),
                    total_payload_len: None,
                    created_us: now_us,
                    buffered_bytes: 0,
                },
            );
        }

        let mut complete_len = None;
        {
            let ctx = self.contexts.get_mut(&key)?;
            // Enforce hdr_len + payload_end <= 65,535 against both the existing first header
            // and any already-buffered tail offset when fragment 0 arrives with IP options.
            if !ctx.first_hdr.is_empty() && ctx.first_hdr.len().checked_add(frag_end)? > 65_535 {
                return None;
            }
            if frag_off == 0 && ctx.first_hdr.is_empty() {
                let existing_max_end = ctx
                    .total_payload_len
                    .or_else(|| ctx.chunks.last().map(|(o, d)| o + d.len()))
                    .unwrap_or(0);
                if parsed.header_len.checked_add(existing_max_end)? > 65_535 {
                    return None;
                }
            }

            // Reject overlapping fragments (RFC 5722 / strict Linux anti-evasion) or ignore exact dup.
            for (off, data) in &ctx.chunks {
                let end = *off + data.len();
                if frag_off == *off && frag_end == end {
                    // Exact duplicate fragment: ignore harmlessly.
                    return None;
                }
                if frag_off < end && frag_end > *off {
                    // Overlapping fragment with different boundaries: drop fragment.
                    return None;
                }
            }

            if ctx.chunks.len() >= MAX_FRAGS_PER_PACKET {
                return None;
            }

            let hdr_bytes = if frag_off == 0 && ctx.first_hdr.is_empty() {
                parsed.header_len
            } else {
                0
            };
            let needed_bytes = parsed.payload.len() + hdr_bytes;
            if self.total_buffered_bytes + needed_bytes > self.max_bytes {
                return None;
            }

            if hdr_bytes > 0 {
                ctx.first_hdr = frame[..parsed.header_len].to_vec();
            }
            if !parsed.more_fragments {
                ctx.total_payload_len = Some(frag_end);
            }

            let pos = ctx.chunks.partition_point(|(off, _)| *off < frag_off);
            ctx.chunks.insert(pos, (frag_off, parsed.payload.to_vec()));
            ctx.buffered_bytes += needed_bytes;
            self.total_buffered_bytes += needed_bytes;

            if let Some(total) = ctx.total_payload_len
                && !ctx.first_hdr.is_empty()
            {
                let mut covered = 0usize;
                let mut contiguous = true;
                for (off, data) in &ctx.chunks {
                    if *off != covered {
                        contiguous = false;
                        break;
                    }
                    covered += data.len();
                }
                if contiguous && covered == total {
                    complete_len = Some(total);
                }
            }
        }

        let total = complete_len?;
        let ctx = self.contexts.remove(&key)?;
        self.total_buffered_bytes = self.total_buffered_bytes.saturating_sub(ctx.buffered_bytes);

        let hdr_len = ctx.first_hdr.len();
        let total_ip_len = hdr_len.checked_add(total)?;
        let len_u16 = u16::try_from(total_ip_len).ok()?;
        let mut out = Vec::with_capacity(total_ip_len);
        out.extend_from_slice(&ctx.first_hdr);
        for (_, chunk) in ctx.chunks {
            out.extend_from_slice(&chunk);
        }
        // Clear MF & fragment offset, update total length & recompute IPv4 header checksum.
        out[2..4].copy_from_slice(&len_u16.to_be_bytes());
        out[6] &= 0x40; // preserve DF if set, clear MF + offset
        out[7] = 0;
        out[10] = 0;
        out[11] = 0;
        let csum = ipv4_header_checksum(&out[..hdr_len]);
        out[10..12].copy_from_slice(&csum.to_be_bytes());
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_fragment_reassembly_and_timeout() {
        let mut reasm = Ipv4Reassembler::default();
        let src = IpAddrBytes::v4(10, 0, 0, 1);
        let dst = IpAddrBytes::v4(10, 0, 0, 2);

        // Fragment 2 arrives first (offset 16, MF=0, len=10).
        let mut f2 = vec![0u8; 20 + 10];
        write_ipv4_header(
            &mut f2,
            &src,
            &dst,
            IP_PROTO_UDP,
            30,
            42,
            false,
            64,
            0,
            ChecksumMode::Software,
        );
        f2[6..8].copy_from_slice(&2u16.to_be_bytes()); // offset 16 bytes (2 * 8)
        f2[10..12].copy_from_slice(&[0, 0]);
        let c2 = ipv4_header_checksum(&f2[..20]);
        f2[10..12].copy_from_slice(&c2.to_be_bytes());
        f2[20..30].copy_from_slice(&[0xB2; 10]);

        let p2 = parse_ip_packet(&f2, ChecksumMode::Software).unwrap();
        assert!(reasm.insert(&f2, &p2, 1000).is_none());
        assert_eq!(reasm.active_contexts(), 1);

        // Fragment 1 arrives second (offset 0, MF=1, len=16).
        let mut f1 = vec![0u8; 20 + 16];
        write_ipv4_header(
            &mut f1,
            &src,
            &dst,
            IP_PROTO_UDP,
            36,
            42,
            false,
            64,
            0,
            ChecksumMode::Software,
        );
        f1[6..8].copy_from_slice(&IPV4_FLAG_MF.to_be_bytes());
        f1[10..12].copy_from_slice(&[0, 0]);
        let c1 = ipv4_header_checksum(&f1[..20]);
        f1[10..12].copy_from_slice(&c1.to_be_bytes());
        f1[20..36].copy_from_slice(&[0xA1; 16]);

        let p1 = parse_ip_packet(&f1, ChecksumMode::Software).unwrap();
        let complete = reasm.insert(&f1, &p1, 2000).expect("should reassemble");
        assert_eq!(reasm.active_contexts(), 0);
        assert_eq!(reasm.buffered_bytes(), 0);

        let parsed = parse_ip_packet(&complete, ChecksumMode::Software).unwrap();
        assert!(!parsed.more_fragments);
        assert_eq!(parsed.frag_offset_bytes, 0);
        assert_eq!(parsed.payload.len(), 26);
        assert_eq!(&parsed.payload[..16], &[0xA1; 16]);
        assert_eq!(&parsed.payload[16..], &[0xB2; 10]);

        // Test timeout eviction.
        assert!(reasm.insert(&f2, &p2, 10_000).is_none());
        assert_eq!(reasm.expire(10_000 + DEFAULT_FRAG_TIMEOUT_US), 1);
        assert_eq!(reasm.active_contexts(), 0);
        assert_eq!(reasm.buffered_bytes(), 0);
    }

    #[test]
    fn ipv4_fragment_rejects_hdr_plus_payload_over_65535_and_caps_frag_count() {
        let mut reasm = Ipv4Reassembler::default();
        let src = IpAddrBytes::v4(10, 0, 0, 1);
        let dst = IpAddrBytes::v4(10, 0, 0, 2);

        // Build a final fragment whose frag_end = 65_520 (<= 65_535) so hdr_len (20) + frag_end = 65_540 > 65_535.
        let frag_off_units: u16 = 8189; // 8189 * 8 = 65_512
        let payload_len = 8usize; // frag_end = 65_520 -> 20 + 65_520 = 65_540 > 65_535
        let mut oversize = vec![0u8; 20 + payload_len];
        write_ipv4_header(
            &mut oversize,
            &src,
            &dst,
            IP_PROTO_UDP,
            20 + payload_len,
            99,
            false,
            64,
            0,
            ChecksumMode::Software,
        );
        oversize[6..8].copy_from_slice(&frag_off_units.to_be_bytes());
        oversize[10..12].copy_from_slice(&[0, 0]);
        let c = ipv4_header_checksum(&oversize[..20]);
        oversize[10..12].copy_from_slice(&c.to_be_bytes());
        let p_over = parse_ip_packet(&oversize, ChecksumMode::Software).unwrap();
        assert!(reasm.insert(&oversize, &p_over, 1000).is_none());
        assert_eq!(
            reasm.active_contexts(),
            0,
            "oversized hdr_len + frag_end > 65535 fragment must be rejected before creating context"
        );

        // Cap fragment count per packet at MAX_FRAGS_PER_PACKET and account for first_hdr.len().
        let mut reasm2 = Ipv4Reassembler::default();
        for i in 0..(MAX_FRAGS_PER_PACKET + 10) {
            let mut frag = vec![0u8; 20 + 8];
            write_ipv4_header(
                &mut frag,
                &src,
                &dst,
                IP_PROTO_UDP,
                28,
                77,
                false,
                64,
                0,
                ChecksumMode::Software,
            );
            let flags_off = IPV4_FLAG_MF | (i as u16);
            frag[6..8].copy_from_slice(&flags_off.to_be_bytes());
            frag[10..12].copy_from_slice(&[0, 0]);
            let cs = ipv4_header_checksum(&frag[..20]);
            frag[10..12].copy_from_slice(&cs.to_be_bytes());
            let parsed = parse_ip_packet(&frag, ChecksumMode::Software).unwrap();
            assert!(reasm2.insert(&frag, &parsed, 1000).is_none());
        }
        assert_eq!(reasm2.active_contexts(), 1);
        // Buffered bytes must equal 20 (first_hdr) + MAX_FRAGS_PER_PACKET * 8 (payloads).
        assert_eq!(reasm2.buffered_bytes(), 20 + MAX_FRAGS_PER_PACKET * 8);
    }
}
