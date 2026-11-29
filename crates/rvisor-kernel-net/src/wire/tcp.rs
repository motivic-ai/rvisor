//! TCP (RFC 9293 / RFC 7323 / RFC 2018 / RFC 2883) wire codec with zero-copy
//! scatter-gather serialization directly from [`ExtentRingBuf`] into TX ring slices.

use crate::buf::ExtentRingBuf;
use crate::wire::checksum::{ChecksumAccum, tcp_checksum};
use crate::wire::ip::{
    IP_PROTO_TCP, IPV4_HDR_LEN, IPV6_HDR_LEN, IpAddrBytes, ParsedIpPacket, parse_ip_packet,
    write_ipv4_header, write_ipv6_header,
};
use crate::wire::nic::ChecksumMode;

/// Minimum TCP header length in bytes (5 32-bit words).
pub const TCP_MIN_HDR_LEN: usize = 20;
/// Maximum TCP options length in bytes (`60 - 20 = 40`).
pub const TCP_MAX_OPT_LEN: usize = 40;

// TCP flag bits (RFC 9293 §3.1).
pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_PSH: u8 = 0x08;
pub const TCP_ACK: u8 = 0x10;
pub const TCP_URG: u8 = 0x20;
pub const TCP_ECE: u8 = 0x40;
pub const TCP_CWR: u8 = 0x80;

/// Parsed TCP header options (MSS, Window Scale, SACK-Permitted, Timestamps, SACK blocks).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TcpOptions {
    pub mss: Option<u16>,
    pub window_scale: Option<u8>,
    pub sack_permitted: bool,
    pub timestamp: Option<(u32, u32)>,
    pub sack_blocks: [(u32, u32); 4],
    pub sack_count: u8,
}

impl TcpOptions {
    /// Compute exact encoded byte length padded to a 4-byte boundary (at most 40 bytes).
    #[inline]
    pub fn encoded_len(&self) -> usize {
        let mut raw = 0usize;
        if self.mss.is_some() {
            raw += 4;
        }
        if self.window_scale.is_some() {
            raw += 3;
        }
        if self.sack_permitted {
            raw += 2;
        }
        if self.timestamp.is_some() {
            // Two leading NOPs when timestamp is the only option (standard Linux 12-byte layout).
            raw += if raw == 0 { 12 } else { 10 };
        }
        if self.sack_count > 0 {
            let max_blocks = (TCP_MAX_OPT_LEN.saturating_sub(raw).saturating_sub(2)) / 8;
            let count = (self.sack_count as usize).min(4).min(max_blocks);
            if count > 0 {
                raw += 2 + count * 8;
            }
        }
        ((raw + 3) & !3).min(TCP_MAX_OPT_LEN)
    }

    /// Encode options into `dst` (must be at least `encoded_len()` bytes) and return written length.
    #[inline]
    pub fn write_to(&self, dst: &mut [u8]) -> usize {
        let mut pos = 0usize;
        if let Some(mss) = self.mss {
            dst[pos] = 2;
            dst[pos + 1] = 4;
            dst[pos + 2..pos + 4].copy_from_slice(&mss.to_be_bytes());
            pos += 4;
        }
        if let Some(ws) = self.window_scale {
            dst[pos] = 3;
            dst[pos + 1] = 3;
            dst[pos + 2] = ws.min(14);
            pos += 3;
        }
        if self.sack_permitted {
            dst[pos] = 4;
            dst[pos + 1] = 2;
            pos += 2;
        }
        if let Some((tsval, tsecr)) = self.timestamp {
            if pos == 0 {
                dst[0] = 1;
                dst[1] = 1;
                pos = 2;
            }
            if pos + 10 <= TCP_MAX_OPT_LEN {
                dst[pos] = 8;
                dst[pos + 1] = 10;
                dst[pos + 2..pos + 6].copy_from_slice(&tsval.to_be_bytes());
                dst[pos + 6..pos + 10].copy_from_slice(&tsecr.to_be_bytes());
                pos += 10;
            }
        }
        if self.sack_count > 0 {
            let rem = TCP_MAX_OPT_LEN.saturating_sub(pos);
            let max_blocks = rem.saturating_sub(2) / 8;
            let count = (self.sack_count as usize).min(4).min(max_blocks);
            if count > 0 {
                dst[pos] = 5;
                dst[pos + 1] = (2 + count * 8) as u8;
                pos += 2;
                for &(l, r) in self.sack_blocks.iter().take(count) {
                    dst[pos..pos + 4].copy_from_slice(&l.to_be_bytes());
                    dst[pos + 4..pos + 8].copy_from_slice(&r.to_be_bytes());
                    pos += 8;
                }
            }
        }
        while !pos.is_multiple_of(4) {
            dst[pos] = 1; // NOP padding
            pos += 1;
        }
        pos
    }

    /// Parse TCP options from a raw header option slice.
    pub fn parse(raw: &[u8]) -> Self {
        let mut opts = Self::default();
        let mut i = 0usize;
        while i < raw.len() {
            match raw[i] {
                0 => break, // End of Option List
                1 => {
                    i += 1; // NOP
                }
                kind => {
                    if i + 1 >= raw.len() {
                        break;
                    }
                    let len = raw[i + 1] as usize;
                    if len < 2 || i + len > raw.len() {
                        break;
                    }
                    match kind {
                        2 if len == 4 => {
                            opts.mss = Some(u16::from_be_bytes([raw[i + 2], raw[i + 3]]));
                        }
                        3 if len == 3 => {
                            opts.window_scale = Some(raw[i + 2].min(14));
                        }
                        4 if len == 2 => {
                            opts.sack_permitted = true;
                        }
                        8 if len == 10 => {
                            let tsval = u32::from_be_bytes([
                                raw[i + 2],
                                raw[i + 3],
                                raw[i + 4],
                                raw[i + 5],
                            ]);
                            let tsecr = u32::from_be_bytes([
                                raw[i + 6],
                                raw[i + 7],
                                raw[i + 8],
                                raw[i + 9],
                            ]);
                            opts.timestamp = Some((tsval, tsecr));
                        }
                        5 if len >= 10 && (len - 2).is_multiple_of(8) => {
                            let blocks = ((len - 2) / 8).min(4);
                            for (b, slot) in opts.sack_blocks.iter_mut().enumerate().take(blocks) {
                                let off = i + 2 + b * 8;
                                let l = u32::from_be_bytes([
                                    raw[off],
                                    raw[off + 1],
                                    raw[off + 2],
                                    raw[off + 3],
                                ]);
                                let r = u32::from_be_bytes([
                                    raw[off + 4],
                                    raw[off + 5],
                                    raw[off + 6],
                                    raw[off + 7],
                                ]);
                                *slot = (l, r);
                            }
                            opts.sack_count = blocks as u8;
                        }
                        _ => {}
                    }
                    i += len;
                }
            }
        }
        opts
    }
}

/// Zero-copy parsed TCP segment view.
#[derive(Copy, Clone, Debug)]
pub struct ParsedTcpSegment<'a> {
    pub src_ip: IpAddrBytes,
    pub dst_ip: IpAddrBytes,
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub urgent_ptr: u16,
    pub ttl: u8,
    pub ipv4_id: u16,
    pub dscp_ecn: u8,
    pub options: TcpOptions,
    pub payload: &'a [u8],
}

impl<'a> ParsedTcpSegment<'a> {
    /// Logical TCP sequence length consumed by this segment (`payload.len() + SYN + FIN`).
    #[inline]
    pub fn seg_len(&self) -> u32 {
        let mut n = self.payload.len() as u32;
        if (self.flags & TCP_SYN) != 0 {
            n = n.wrapping_add(1);
        }
        if (self.flags & TCP_FIN) != 0 {
            n = n.wrapping_add(1);
        }
        n
    }
}

/// Parse a TCP segment from an already-parsed IPv4/IPv6 packet.
#[inline]
pub fn parse_tcp_from_ip<'a>(
    ip: &ParsedIpPacket<'a>,
    csum: ChecksumMode,
) -> Option<ParsedTcpSegment<'a>> {
    if ip.protocol != IP_PROTO_TCP {
        return None;
    }
    let tcp_slice = ip.payload;
    if tcp_slice.len() < TCP_MIN_HDR_LEN {
        return None;
    }
    let data_offset = ((tcp_slice[12] >> 4) as usize) * 4;
    if data_offset < TCP_MIN_HDR_LEN || data_offset > tcp_slice.len() {
        return None;
    }
    if csum == ChecksumMode::Software && tcp_checksum(&ip.src_ip, &ip.dst_ip, tcp_slice) != 0 {
        return None;
    }

    let src_port = u16::from_be_bytes([tcp_slice[0], tcp_slice[1]]);
    let dst_port = u16::from_be_bytes([tcp_slice[2], tcp_slice[3]]);
    let seq = u32::from_be_bytes([tcp_slice[4], tcp_slice[5], tcp_slice[6], tcp_slice[7]]);
    let ack = u32::from_be_bytes([tcp_slice[8], tcp_slice[9], tcp_slice[10], tcp_slice[11]]);
    let flags = tcp_slice[13];
    let window = u16::from_be_bytes([tcp_slice[14], tcp_slice[15]]);
    let urgent_ptr = u16::from_be_bytes([tcp_slice[18], tcp_slice[19]]);
    let options = if data_offset > TCP_MIN_HDR_LEN {
        TcpOptions::parse(&tcp_slice[TCP_MIN_HDR_LEN..data_offset])
    } else {
        TcpOptions::default()
    };
    let payload = &tcp_slice[data_offset..];

    Some(ParsedTcpSegment {
        src_ip: ip.src_ip,
        dst_ip: ip.dst_ip,
        src_port,
        dst_port,
        seq,
        ack,
        flags,
        window,
        urgent_ptr,
        ttl: ip.ttl,
        ipv4_id: ip.ipv4_id,
        dscp_ecn: ip.dscp_ecn,
        options,
        payload,
    })
}

/// Convenience helper: parse IPv4/IPv6 + TCP in one call.
#[inline]
pub fn parse_ip_tcp<'a>(frame: &'a [u8], csum: ChecksumMode) -> Option<ParsedTcpSegment<'a>> {
    let ip = parse_ip_packet(frame, csum)?;
    parse_tcp_from_ip(&ip, csum)
}

/// Compute total serialized byte length for an IP + TCP packet.
#[inline]
pub fn tcp_packet_len(ip_version: u8, options: &TcpOptions, payload_len: usize) -> usize {
    let ip_hdr_len = if ip_version == 4 {
        IPV4_HDR_LEN
    } else {
        IPV6_HDR_LEN
    };
    ip_hdr_len + TCP_MIN_HDR_LEN + options.encoded_len() + payload_len
}

/// Parameters for writing an IP + TCP header directly into a TX slice.
#[derive(Copy, Clone, Debug)]
pub struct TcpTxParams<'a> {
    pub src_ip: &'a IpAddrBytes,
    pub dst_ip: &'a IpAddrBytes,
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub ipv4_id: u16,
    pub ttl: u8,
    pub dscp_ecn: u8,
    pub options: &'a TcpOptions,
    pub csum: ChecksumMode,
}

/// Write a complete IP + TCP packet with a contiguous `payload` slice directly into `dst`.
#[inline]
pub fn write_ip_tcp_into(dst: &mut [u8], p: &TcpTxParams<'_>, payload: &[u8]) -> usize {
    let ip_hdr_len = if p.src_ip.version == 4 {
        IPV4_HDR_LEN
    } else {
        IPV6_HDR_LEN
    };
    let opt_len = p.options.encoded_len();
    let tcp_hdr_len = TCP_MIN_HDR_LEN + opt_len;
    let total_len = ip_hdr_len + tcp_hdr_len + payload.len();
    debug_assert_eq!(dst.len(), total_len);

    if p.src_ip.version == 4 {
        write_ipv4_header(
            &mut dst[..IPV4_HDR_LEN],
            p.src_ip,
            p.dst_ip,
            IP_PROTO_TCP,
            total_len,
            p.ipv4_id,
            true,
            p.ttl,
            p.dscp_ecn,
            p.csum,
        );
    } else {
        write_ipv6_header(
            &mut dst[..IPV6_HDR_LEN],
            p.src_ip,
            p.dst_ip,
            IP_PROTO_TCP,
            tcp_hdr_len + payload.len(),
            p.ttl,
            p.dscp_ecn,
        );
    }

    let tcp = &mut dst[ip_hdr_len..total_len];
    write_tcp_header_fields(&mut tcp[..tcp_hdr_len], p, tcp_hdr_len);
    if !payload.is_empty() {
        tcp[tcp_hdr_len..].copy_from_slice(payload);
    }
    if p.csum == ChecksumMode::Software {
        let sum = tcp_checksum(p.src_ip, p.dst_ip, tcp);
        tcp[16..18].copy_from_slice(&sum.to_be_bytes());
    }
    total_len
}

/// Zero-copy scatter-gather serialization directly from an [`ExtentRingBuf`] into `dst`.
///
/// Eliminates intermediate `payload_scratch` copies and per-packet heap allocations on
/// bulk 1500 B and 64 KiB GSO TCP transfers!
#[inline]
pub fn write_ip_tcp_from_extents(
    dst: &mut [u8],
    p: &TcpTxParams<'_>,
    tx_buf: &ExtentRingBuf,
    payload_offset: usize,
    payload_len: usize,
) -> usize {
    let ip_hdr_len = if p.src_ip.version == 4 {
        IPV4_HDR_LEN
    } else {
        IPV6_HDR_LEN
    };
    let opt_len = p.options.encoded_len();
    let tcp_hdr_len = TCP_MIN_HDR_LEN + opt_len;
    let total_len = ip_hdr_len + tcp_hdr_len + payload_len;
    debug_assert_eq!(dst.len(), total_len);

    if p.src_ip.version == 4 {
        write_ipv4_header(
            &mut dst[..IPV4_HDR_LEN],
            p.src_ip,
            p.dst_ip,
            IP_PROTO_TCP,
            total_len,
            p.ipv4_id,
            true,
            p.ttl,
            p.dscp_ecn,
            p.csum,
        );
    } else {
        write_ipv6_header(
            &mut dst[..IPV6_HDR_LEN],
            p.src_ip,
            p.dst_ip,
            IP_PROTO_TCP,
            tcp_hdr_len + payload_len,
            p.ttl,
            p.dscp_ecn,
        );
    }

    let tcp = &mut dst[ip_hdr_len..total_len];
    write_tcp_header_fields(&mut tcp[..tcp_hdr_len], p, tcp_hdr_len);

    if p.csum == ChecksumMode::Software {
        let mut acc = ChecksumAccum::new();
        acc.add_pseudo_header(
            p.src_ip,
            p.dst_ip,
            IP_PROTO_TCP,
            (tcp_hdr_len + payload_len) as u32,
        );
        acc.add_slice(&tcp[..tcp_hdr_len]);
        if payload_len > 0 {
            let mut pos = tcp_hdr_len;
            let copied = tx_buf.for_each_slice(payload_offset, payload_len, |slice| {
                acc.add_slice(slice);
                tcp[pos..pos + slice.len()].copy_from_slice(slice);
                pos += slice.len();
            });
            debug_assert_eq!(copied, payload_len);
        }
        let sum = acc.finalize();
        tcp[16..18].copy_from_slice(&sum.to_be_bytes());
    } else if payload_len > 0 {
        let copied = tx_buf.peek_at_into(payload_offset, &mut tcp[tcp_hdr_len..]);
        debug_assert_eq!(copied, payload_len);
    }

    total_len
}

#[inline]
fn write_tcp_header_fields(tcp_hdr: &mut [u8], p: &TcpTxParams<'_>, tcp_hdr_len: usize) {
    tcp_hdr[0..2].copy_from_slice(&p.src_port.to_be_bytes());
    tcp_hdr[2..4].copy_from_slice(&p.dst_port.to_be_bytes());
    tcp_hdr[4..8].copy_from_slice(&p.seq.to_be_bytes());
    tcp_hdr[8..12].copy_from_slice(&p.ack.to_be_bytes());
    tcp_hdr[12] = ((tcp_hdr_len / 4) as u8) << 4;
    tcp_hdr[13] = p.flags;
    tcp_hdr[14..16].copy_from_slice(&p.window.to_be_bytes());
    tcp_hdr[16] = 0;
    tcp_hdr[17] = 0;
    tcp_hdr[18] = 0;
    tcp_hdr[19] = 0;
    if tcp_hdr_len > TCP_MIN_HDR_LEN {
        let written = p
            .options
            .write_to(&mut tcp_hdr[TCP_MIN_HDR_LEN..tcp_hdr_len]);
        debug_assert_eq!(written, tcp_hdr_len - TCP_MIN_HDR_LEN);
    }
}

/// Convenience helper allocating a `Vec<u8>` packet (used in tests and control-plane packets).
pub fn build_ip_tcp_vec(p: &TcpTxParams<'_>, payload: &[u8]) -> Vec<u8> {
    let total = tcp_packet_len(p.src_ip.version, p.options, payload.len());
    let mut buf = vec![0u8; total];
    write_ip_tcp_into(&mut buf, p, payload);
    buf
}
