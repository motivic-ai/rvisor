//! Wire-format IPv4 (RFC 791), IPv6 (RFC 8200), and TCP (RFC 9293 / 7323 / 2018)
//! packet parser, serializer, and Internet checksum implementation.

/// IP protocol number for TCP.
pub const IP_PROTO_TCP: u8 = 6;
/// Minimum IPv4 header length in bytes.
pub const IPV4_HDR_LEN: usize = 20;
/// Fixed IPv6 header length in bytes.
pub const IPV6_HDR_LEN: usize = 40;
/// Minimum TCP header length in bytes.
pub const TCP_MIN_HDR_LEN: usize = 20;

pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_PSH: u8 = 0x08;
pub const TCP_ACK: u8 = 0x10;

/// Checksum calculation mode (mirrors virtio / virtual-NIC ring offload).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ChecksumMode {
    /// Compute and verify full RFC 1071 IPv4 + TCP checksums in software.
    Software,
    /// Checksum offloaded to virtual NIC / worker switch (M6 T5).
    Offloaded,
}

/// IP address stored as fixed 16-byte plain data (IPv4 uses first 4 bytes when `version == 4`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct IpAddrBytes {
    pub version: u8,
    pub bytes: [u8; 16],
}

impl IpAddrBytes {
    pub const fn v4(a: u8, b: u8, c: u8, d: u8) -> Self {
        let mut bytes = [0u8; 16];
        bytes[0] = a;
        bytes[1] = b;
        bytes[2] = c;
        bytes[3] = d;
        Self { version: 4, bytes }
    }

    pub const fn v6(bytes: [u8; 16]) -> Self {
        Self { version: 6, bytes }
    }

    pub const fn v4_octets(&self) -> [u8; 4] {
        [self.bytes[0], self.bytes[1], self.bytes[2], self.bytes[3]]
    }
}

/// Parsed TCP options relevant to RFC 9293 / RFC 7323 / RFC 2018.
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
    /// Encoded byte length (padded to 4-byte boundary).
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
            raw += 10;
        }
        if self.sack_count > 0 {
            raw += 2 + (self.sack_count as usize) * 8;
        }
        (raw + 3) & !3
    }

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
            dst[pos + 2] = ws;
            pos += 3;
        }
        if self.sack_permitted {
            dst[pos] = 4;
            dst[pos + 1] = 2;
            pos += 2;
        }
        if let Some((tsval, tsecr)) = self.timestamp {
            // Two leading NOPs align the 10-byte timestamp option when alone.
            if pos == 0 {
                dst[0] = 1;
                dst[1] = 1;
                pos = 2;
            }
            dst[pos] = 8;
            dst[pos + 1] = 10;
            dst[pos + 2..pos + 6].copy_from_slice(&tsval.to_be_bytes());
            dst[pos + 6..pos + 10].copy_from_slice(&tsecr.to_be_bytes());
            pos += 10;
        }
        if self.sack_count > 0 {
            let count = (self.sack_count as usize).min(4);
            dst[pos] = 5;
            dst[pos + 1] = (2 + count * 8) as u8;
            pos += 2;
            for &(l, r) in self.sack_blocks.iter().take(count) {
                dst[pos..pos + 4].copy_from_slice(&l.to_be_bytes());
                dst[pos + 4..pos + 8].copy_from_slice(&r.to_be_bytes());
                pos += 8;
            }
        }
        while !pos.is_multiple_of(4) {
            dst[pos] = 1; // NOP padding
            pos += 1;
        }
        pos
    }

    pub fn parse(raw: &[u8]) -> Self {
        let mut opts = Self::default();
        let mut i = 0usize;
        while i < raw.len() {
            match raw[i] {
                0 => break, // EOL
                1 => {
                    i += 1;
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

/// Zero-copy parsed IP + TCP packet view.
#[derive(Copy, Clone, Debug)]
pub struct ParsedTcpPacket<'a> {
    pub src_ip: IpAddrBytes,
    pub dst_ip: IpAddrBytes,
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub options: TcpOptions,
    pub payload: &'a [u8],
}

/// Compute RFC 1071 ones-complement sum over a byte slice.
#[inline]
pub fn checksum_accumulate(mut sum: u64, data: &[u8]) -> u64 {
    let (chunks, rem) = data.as_chunks::<8>();
    for c in chunks {
        let a = u16::from_be_bytes([c[0], c[1]]) as u64;
        let b = u16::from_be_bytes([c[2], c[3]]) as u64;
        let d = u16::from_be_bytes([c[4], c[5]]) as u64;
        let e = u16::from_be_bytes([c[6], c[7]]) as u64;
        sum += a + b + d + e;
    }
    let mut i = 0;
    while i + 1 < rem.len() {
        sum += u16::from_be_bytes([rem[i], rem[i + 1]]) as u64;
        i += 2;
    }
    if i < rem.len() {
        sum += (rem[i] as u64) << 8;
    }
    sum
}

#[inline]
pub fn checksum_finalize(mut sum: u64) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[inline]
pub fn ipv4_header_checksum(hdr: &[u8]) -> u16 {
    checksum_finalize(checksum_accumulate(0, hdr))
}

#[inline]
pub fn tcp_checksum(src: &IpAddrBytes, dst: &IpAddrBytes, tcp_seg: &[u8]) -> u16 {
    let mut sum = 0u64;
    if src.version == 4 {
        sum = checksum_accumulate(sum, &src.bytes[..4]);
        sum = checksum_accumulate(sum, &dst.bytes[..4]);
        sum += IP_PROTO_TCP as u64;
        sum += tcp_seg.len() as u64;
    } else {
        sum = checksum_accumulate(sum, &src.bytes);
        sum = checksum_accumulate(sum, &dst.bytes);
        let len_bytes = (tcp_seg.len() as u32).to_be_bytes();
        sum = checksum_accumulate(sum, &len_bytes);
        sum += IP_PROTO_TCP as u64;
    }
    sum = checksum_accumulate(sum, tcp_seg);
    checksum_finalize(sum)
}

/// Parse an IPv4 or IPv6 packet containing a TCP segment.
pub fn parse_ip_tcp<'a>(frame: &'a [u8], csum: ChecksumMode) -> Option<ParsedTcpPacket<'a>> {
    if frame.is_empty() {
        return None;
    }
    let version = frame[0] >> 4;
    let (src_ip, dst_ip, tcp_slice) = match version {
        4 => {
            if frame.len() < IPV4_HDR_LEN {
                return None;
            }
            let ihl = ((frame[0] & 0x0f) as usize) * 4;
            if ihl < IPV4_HDR_LEN || frame.len() < ihl {
                return None;
            }
            if frame[9] != IP_PROTO_TCP {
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
            let src = IpAddrBytes::v4(frame[12], frame[13], frame[14], frame[15]);
            let dst = IpAddrBytes::v4(frame[16], frame[17], frame[18], frame[19]);
            (src, dst, &frame[ihl..end])
        }
        6 => {
            if frame.len() < IPV6_HDR_LEN {
                return None;
            }
            if frame[6] != IP_PROTO_TCP {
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
            let mut s = [0u8; 16];
            let mut d = [0u8; 16];
            s.copy_from_slice(&frame[8..24]);
            d.copy_from_slice(&frame[24..40]);
            (
                IpAddrBytes::v6(s),
                IpAddrBytes::v6(d),
                &frame[IPV6_HDR_LEN..end],
            )
        }
        _ => return None,
    };

    if tcp_slice.len() < TCP_MIN_HDR_LEN {
        return None;
    }
    let data_offset = ((tcp_slice[12] >> 4) as usize) * 4;
    if data_offset < TCP_MIN_HDR_LEN || data_offset > tcp_slice.len() {
        return None;
    }
    if csum == ChecksumMode::Software && tcp_checksum(&src_ip, &dst_ip, tcp_slice) != 0 {
        return None;
    }

    let src_port = u16::from_be_bytes([tcp_slice[0], tcp_slice[1]]);
    let dst_port = u16::from_be_bytes([tcp_slice[2], tcp_slice[3]]);
    let seq = u32::from_be_bytes([tcp_slice[4], tcp_slice[5], tcp_slice[6], tcp_slice[7]]);
    let ack = u32::from_be_bytes([tcp_slice[8], tcp_slice[9], tcp_slice[10], tcp_slice[11]]);
    let flags = tcp_slice[13];
    let window = u16::from_be_bytes([tcp_slice[14], tcp_slice[15]]);
    let options = if data_offset > TCP_MIN_HDR_LEN {
        TcpOptions::parse(&tcp_slice[TCP_MIN_HDR_LEN..data_offset])
    } else {
        TcpOptions::default()
    };
    let payload = &tcp_slice[data_offset..];

    Some(ParsedTcpPacket {
        src_ip,
        dst_ip,
        src_port,
        dst_port,
        seq,
        ack,
        flags,
        window,
        options,
        payload,
    })
}

/// Serialize a complete IPv4 or IPv6 + TCP packet into `out` (cleared first).
#[allow(clippy::too_many_arguments)]
pub fn write_ip_tcp(
    out: &mut Vec<u8>,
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
    csum: ChecksumMode,
) {
    let ip_hdr_len = if src_ip.version == 4 {
        IPV4_HDR_LEN
    } else {
        IPV6_HDR_LEN
    };
    let mut opt_buf = [0u8; 40];
    let opt_len = options.write_to(&mut opt_buf);
    let tcp_hdr_len = TCP_MIN_HDR_LEN + opt_len;
    let total_len = ip_hdr_len + tcp_hdr_len + payload.len();

    out.clear();
    out.resize(total_len, 0);

    if src_ip.version == 4 {
        out[0] = 0x45;
        let ip_len_field = u16::try_from(total_len).unwrap_or(0);
        out[2..4].copy_from_slice(&ip_len_field.to_be_bytes());
        out[6] = 0x40; // DF
        out[8] = 64; // TTL
        out[9] = IP_PROTO_TCP;
        out[12..16].copy_from_slice(&src_ip.bytes[..4]);
        out[16..20].copy_from_slice(&dst_ip.bytes[..4]);
        if csum == ChecksumMode::Software {
            let hdr_csum = ipv4_header_checksum(&out[..IPV4_HDR_LEN]);
            out[10..12].copy_from_slice(&hdr_csum.to_be_bytes());
        }
    } else {
        out[0] = 0x60;
        let payload_len = u16::try_from(tcp_hdr_len + payload.len()).unwrap_or(0);
        out[4..6].copy_from_slice(&payload_len.to_be_bytes());
        out[6] = IP_PROTO_TCP;
        out[7] = 64; // Hop limit
        out[8..24].copy_from_slice(&src_ip.bytes);
        out[24..40].copy_from_slice(&dst_ip.bytes);
    }

    let tcp = &mut out[ip_hdr_len..];
    tcp[0..2].copy_from_slice(&src_port.to_be_bytes());
    tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
    tcp[4..8].copy_from_slice(&seq.to_be_bytes());
    tcp[8..12].copy_from_slice(&ack.to_be_bytes());
    tcp[12] = ((tcp_hdr_len / 4) as u8) << 4;
    tcp[13] = flags;
    tcp[14..16].copy_from_slice(&window.to_be_bytes());
    if opt_len > 0 {
        tcp[TCP_MIN_HDR_LEN..tcp_hdr_len].copy_from_slice(&opt_buf[..opt_len]);
    }
    if !payload.is_empty() {
        tcp[tcp_hdr_len..].copy_from_slice(payload);
    }
    if csum == ChecksumMode::Software {
        let tcp_csum = tcp_checksum(src_ip, dst_ip, tcp);
        tcp[16..18].copy_from_slice(&tcp_csum.to_be_bytes());
    }
}

/// Fast 4-tuple RSS flow hash (symmetric/asymmetric Toeplitz-like mixing) for shard steering.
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
    // Symmetric XOR/add combination so both directions of a flow hash to the same shard.
    let ip_mix = (a ^ b).wrapping_add(a.wrapping_add(b));
    let port_mix = (sp ^ dp) | ((sp.wrapping_add(dp)) << 16);
    let mut h = ip_mix ^ (port_mix.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    Some(h)
}
