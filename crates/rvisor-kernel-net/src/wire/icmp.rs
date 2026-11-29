//! ICMPv4 (RFC 792) and ICMPv6 (RFC 4443) wire parser, serializer, and quoted
//! error header extraction for PMTUD, error propagation, and egress NAT.

use crate::wire::checksum::{icmpv4_checksum, icmpv6_checksum};
use crate::wire::ip::{
    IP_PROTO_ICMP, IP_PROTO_ICMPV6, IPV4_HDR_LEN, IPV6_HDR_LEN, IpAddrBytes, ParsedIpPacket,
    parse_ip_packet, write_ipv4_header, write_ipv6_header,
};
use crate::wire::nic::ChecksumMode;

/// Minimum ICMP header length in bytes (type, code, checksum, 4-byte rest).
pub const ICMP_HDR_LEN: usize = 8;

// ICMPv4 message types & codes.
pub const ICMPV4_ECHO_REPLY: u8 = 0;
pub const ICMPV4_DEST_UNREACH: u8 = 3;
pub const ICMPV4_ECHO_REQUEST: u8 = 8;
pub const ICMPV4_TIME_EXCEEDED: u8 = 11;

pub const ICMPV4_CODE_NET_UNREACH: u8 = 0;
pub const ICMPV4_CODE_HOST_UNREACH: u8 = 1;
pub const ICMPV4_CODE_PROTO_UNREACH: u8 = 2;
pub const ICMPV4_CODE_PORT_UNREACH: u8 = 3;
pub const ICMPV4_CODE_FRAG_NEEDED: u8 = 4;

// ICMPv6 message types & codes.
pub const ICMPV6_DEST_UNREACH: u8 = 1;
pub const ICMPV6_PACKET_TOO_BIG: u8 = 2;
pub const ICMPV6_TIME_EXCEEDED: u8 = 3;
pub const ICMPV6_ECHO_REQUEST: u8 = 128;
pub const ICMPV6_ECHO_REPLY: u8 = 129;

pub const ICMPV6_CODE_NO_ROUTE: u8 = 0;
pub const ICMPV6_CODE_ADDR_UNREACH: u8 = 3;
pub const ICMPV6_CODE_PORT_UNREACH: u8 = 4;

/// Decoded quoted inner transport flow from an ICMP error payload.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QuotedFlow {
    pub ip_version: u8,
    pub inner_src_ip: IpAddrBytes,
    pub inner_dst_ip: IpAddrBytes,
    pub inner_proto: u8,
    pub inner_src_port: u16,
    pub inner_dst_port: u16,
    /// Offset of the quoted IP header inside the ICMP payload (`0` right after 8-byte ICMP hdr).
    pub inner_ip_hdr_len: usize,
}

/// Semantic ICMP error extracted from an ICMPv4 or ICMPv6 error message.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum IcmpErrorKind {
    PortUnreachable,
    HostUnreachable,
    NetUnreachable,
    PacketTooBig { mtu: u32 },
    TimeExceeded,
}

/// Zero-copy parsed ICMPv4 or ICMPv6 message.
#[derive(Copy, Clone, Debug)]
pub struct ParsedIcmpPacket<'a> {
    pub ip_version: u8,
    pub src_ip: IpAddrBytes,
    pub dst_ip: IpAddrBytes,
    pub icmp_type: u8,
    pub code: u8,
    pub rest_of_header: [u8; 4],
    pub payload: &'a [u8],
}

impl<'a> ParsedIcmpPacket<'a> {
    #[inline]
    pub fn echo_id(&self) -> u16 {
        u16::from_be_bytes([self.rest_of_header[0], self.rest_of_header[1]])
    }

    #[inline]
    pub fn echo_seq(&self) -> u16 {
        u16::from_be_bytes([self.rest_of_header[2], self.rest_of_header[3]])
    }

    #[inline]
    pub fn is_echo_request(&self) -> bool {
        (self.ip_version == 4 && self.icmp_type == ICMPV4_ECHO_REQUEST)
            || (self.ip_version == 6 && self.icmp_type == ICMPV6_ECHO_REQUEST)
    }

    #[inline]
    pub fn is_echo_reply(&self) -> bool {
        (self.ip_version == 4 && self.icmp_type == ICMPV4_ECHO_REPLY)
            || (self.ip_version == 6 && self.icmp_type == ICMPV6_ECHO_REPLY)
    }

    /// Classify ICMP error type and extract quoted inner flow tuple if this is an error message.
    pub fn parse_error(&self) -> Option<(IcmpErrorKind, QuotedFlow)> {
        let kind = if self.ip_version == 4 {
            match (self.icmp_type, self.code) {
                (ICMPV4_DEST_UNREACH, ICMPV4_CODE_PORT_UNREACH) => IcmpErrorKind::PortUnreachable,
                (ICMPV4_DEST_UNREACH, ICMPV4_CODE_HOST_UNREACH) => IcmpErrorKind::HostUnreachable,
                (ICMPV4_DEST_UNREACH, ICMPV4_CODE_NET_UNREACH) => IcmpErrorKind::NetUnreachable,
                (ICMPV4_DEST_UNREACH, ICMPV4_CODE_FRAG_NEEDED) => {
                    let mtu =
                        u16::from_be_bytes([self.rest_of_header[2], self.rest_of_header[3]]) as u32;
                    IcmpErrorKind::PacketTooBig { mtu }
                }
                (ICMPV4_TIME_EXCEEDED, _) => IcmpErrorKind::TimeExceeded,
                _ => return None,
            }
        } else {
            match (self.icmp_type, self.code) {
                (ICMPV6_DEST_UNREACH, ICMPV6_CODE_PORT_UNREACH) => IcmpErrorKind::PortUnreachable,
                (ICMPV6_DEST_UNREACH, ICMPV6_CODE_ADDR_UNREACH) => IcmpErrorKind::HostUnreachable,
                (ICMPV6_DEST_UNREACH, ICMPV6_CODE_NO_ROUTE) => IcmpErrorKind::NetUnreachable,
                (ICMPV6_PACKET_TOO_BIG, _) => {
                    let mtu = u32::from_be_bytes(self.rest_of_header);
                    IcmpErrorKind::PacketTooBig { mtu }
                }
                (ICMPV6_TIME_EXCEEDED, _) => IcmpErrorKind::TimeExceeded,
                _ => return None,
            }
        };

        let quoted = parse_quoted_flow(self.ip_version, self.payload)?;
        Some((kind, quoted))
    }
}

/// Extract inner 5-tuple from the quoted IP header + first 8 bytes of L4 header inside an ICMP error.
pub fn parse_quoted_flow(expected_version: u8, payload: &[u8]) -> Option<QuotedFlow> {
    if expected_version == 4 {
        if payload.len() < IPV4_HDR_LEN + 8 || (payload[0] >> 4) != 4 {
            return None;
        }
        let ihl = ((payload[0] & 0x0f) as usize) * 4;
        if ihl < IPV4_HDR_LEN || payload.len() < ihl + 8 {
            return None;
        }
        let inner_proto = payload[9];
        let inner_src_ip = IpAddrBytes::v4(payload[12], payload[13], payload[14], payload[15]);
        let inner_dst_ip = IpAddrBytes::v4(payload[16], payload[17], payload[18], payload[19]);
        let l4 = &payload[ihl..];
        let (inner_src_port, inner_dst_port) = if inner_proto == IP_PROTO_ICMP {
            // Quoted ICMP Echo: rest[0..2] at l4[4..6] is Echo ID.
            (u16::from_be_bytes([l4[4], l4[5]]), 0)
        } else {
            (
                u16::from_be_bytes([l4[0], l4[1]]),
                u16::from_be_bytes([l4[2], l4[3]]),
            )
        };
        Some(QuotedFlow {
            ip_version: 4,
            inner_src_ip,
            inner_dst_ip,
            inner_proto,
            inner_src_port,
            inner_dst_port,
            inner_ip_hdr_len: ihl,
        })
    } else {
        if payload.len() < IPV6_HDR_LEN + 8 || (payload[0] >> 4) != 6 {
            return None;
        }
        let inner_proto = payload[6];
        let mut s = [0u8; 16];
        let mut d = [0u8; 16];
        s.copy_from_slice(&payload[8..24]);
        d.copy_from_slice(&payload[24..40]);
        let l4 = &payload[IPV6_HDR_LEN..];
        let (inner_src_port, inner_dst_port) = if inner_proto == IP_PROTO_ICMPV6 {
            (u16::from_be_bytes([l4[4], l4[5]]), 0)
        } else {
            (
                u16::from_be_bytes([l4[0], l4[1]]),
                u16::from_be_bytes([l4[2], l4[3]]),
            )
        };
        Some(QuotedFlow {
            ip_version: 6,
            inner_src_ip: IpAddrBytes::v6(s),
            inner_dst_ip: IpAddrBytes::v6(d),
            inner_proto,
            inner_src_port,
            inner_dst_port,
            inner_ip_hdr_len: IPV6_HDR_LEN,
        })
    }
}

/// Parse an ICMPv4 or ICMPv6 packet from an already-parsed L3 packet.
#[inline]
pub fn parse_icmp_from_ip<'a>(
    ip: &ParsedIpPacket<'a>,
    csum: ChecksumMode,
) -> Option<ParsedIcmpPacket<'a>> {
    let valid_proto = (ip.version == 4 && ip.protocol == IP_PROTO_ICMP)
        || (ip.version == 6 && ip.protocol == IP_PROTO_ICMPV6);
    if !valid_proto || ip.payload.len() < ICMP_HDR_LEN {
        return None;
    }
    if csum == ChecksumMode::Software {
        let check = if ip.version == 4 {
            icmpv4_checksum(ip.payload)
        } else {
            icmpv6_checksum(&ip.src_ip, &ip.dst_ip, ip.payload)
        };
        if check != 0 {
            return None;
        }
    }
    Some(ParsedIcmpPacket {
        ip_version: ip.version,
        src_ip: ip.src_ip,
        dst_ip: ip.dst_ip,
        icmp_type: ip.payload[0],
        code: ip.payload[1],
        rest_of_header: [ip.payload[4], ip.payload[5], ip.payload[6], ip.payload[7]],
        payload: &ip.payload[ICMP_HDR_LEN..],
    })
}

/// Parse an IP + ICMPv4/v6 packet in one call.
#[inline]
pub fn parse_ip_icmp<'a>(frame: &'a [u8], csum: ChecksumMode) -> Option<ParsedIcmpPacket<'a>> {
    let ip = parse_ip_packet(frame, csum)?;
    parse_icmp_from_ip(&ip, csum)
}

/// Total wire length of an IP + ICMP packet.
#[inline]
pub const fn icmp_packet_len(ip_version: u8, payload_len: usize) -> usize {
    let ip_hdr_len = if ip_version == 4 {
        IPV4_HDR_LEN
    } else {
        IPV6_HDR_LEN
    };
    ip_hdr_len + ICMP_HDR_LEN + payload_len
}

/// Write an IPv4/IPv6 + ICMP message directly into `dst`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn write_ip_icmp_into(
    dst: &mut [u8],
    src_ip: &IpAddrBytes,
    dst_ip: &IpAddrBytes,
    icmp_type: u8,
    code: u8,
    rest_of_header: [u8; 4],
    ipv4_id: u16,
    ttl: u8,
    payload: &[u8],
    csum: ChecksumMode,
) -> usize {
    let ip_hdr_len = if src_ip.version == 4 {
        IPV4_HDR_LEN
    } else {
        IPV6_HDR_LEN
    };
    let icmp_len = ICMP_HDR_LEN + payload.len();
    let total_len = ip_hdr_len + icmp_len;
    debug_assert_eq!(dst.len(), total_len);

    if src_ip.version == 4 {
        write_ipv4_header(
            &mut dst[..IPV4_HDR_LEN],
            src_ip,
            dst_ip,
            IP_PROTO_ICMP,
            total_len,
            ipv4_id,
            true,
            ttl,
            0,
            csum,
        );
    } else {
        write_ipv6_header(
            &mut dst[..IPV6_HDR_LEN],
            src_ip,
            dst_ip,
            IP_PROTO_ICMPV6,
            icmp_len,
            ttl,
            0,
        );
    }

    let icmp = &mut dst[ip_hdr_len..total_len];
    icmp[0] = icmp_type;
    icmp[1] = code;
    icmp[2] = 0;
    icmp[3] = 0;
    icmp[4..8].copy_from_slice(&rest_of_header);
    icmp[ICMP_HDR_LEN..].copy_from_slice(payload);
    if csum == ChecksumMode::Software {
        let sum = if src_ip.version == 4 {
            icmpv4_checksum(icmp)
        } else {
            icmpv6_checksum(src_ip, dst_ip, icmp)
        };
        icmp[2..4].copy_from_slice(&sum.to_be_bytes());
    }
    total_len
}

/// Build an ICMPv4/ICMPv6 Echo Request or Reply packet.
#[allow(clippy::too_many_arguments)]
pub fn build_icmp_echo_vec(
    src_ip: &IpAddrBytes,
    dst_ip: &IpAddrBytes,
    is_reply: bool,
    echo_id: u16,
    echo_seq: u16,
    ipv4_id: u16,
    ttl: u8,
    payload: &[u8],
    csum: ChecksumMode,
) -> Vec<u8> {
    let icmp_type = match (src_ip.version, is_reply) {
        (4, false) => ICMPV4_ECHO_REQUEST,
        (4, true) => ICMPV4_ECHO_REPLY,
        (_, false) => ICMPV6_ECHO_REQUEST,
        (_, true) => ICMPV6_ECHO_REPLY,
    };
    let id_b = echo_id.to_be_bytes();
    let seq_b = echo_seq.to_be_bytes();
    let rest = [id_b[0], id_b[1], seq_b[0], seq_b[1]];
    let total = icmp_packet_len(src_ip.version, payload.len());
    let mut buf = vec![0u8; total];
    write_ip_icmp_into(
        &mut buf, src_ip, dst_ip, icmp_type, 0, rest, ipv4_id, ttl, payload, csum,
    );
    buf
}

/// Build an ICMPv4 Fragmentation Needed (type 3, code 4) or ICMPv6 Packet Too Big (type 2) packet
/// quoting `original_ip_packet`.
pub fn build_icmp_ptb_vec(
    src_ip: &IpAddrBytes,
    dst_ip: &IpAddrBytes,
    next_hop_mtu: u32,
    original_ip_packet: &[u8],
    csum: ChecksumMode,
) -> Vec<u8> {
    let (icmp_type, code, rest, max_quote) = if src_ip.version == 4 {
        let mtu16 = (next_hop_mtu.min(u16::MAX as u32) as u16).to_be_bytes();
        (
            ICMPV4_DEST_UNREACH,
            ICMPV4_CODE_FRAG_NEEDED,
            [0, 0, mtu16[0], mtu16[1]],
            (IPV4_HDR_LEN + 8).min(original_ip_packet.len()),
        )
    } else {
        (
            ICMPV6_PACKET_TOO_BIG,
            0,
            next_hop_mtu.to_be_bytes(),
            (IPV6_HDR_LEN + 64).min(original_ip_packet.len()),
        )
    };
    let quote = &original_ip_packet[..max_quote];
    let total = icmp_packet_len(src_ip.version, quote.len());
    let mut buf = vec![0u8; total];
    write_ip_icmp_into(
        &mut buf, src_ip, dst_ip, icmp_type, code, rest, 0, 64, quote, csum,
    );
    buf
}

/// Build an ICMPv4/ICMPv6 Port Unreachable error quoting `original_ip_packet`.
pub fn build_icmp_port_unreach_vec(
    src_ip: &IpAddrBytes,
    dst_ip: &IpAddrBytes,
    original_ip_packet: &[u8],
    csum: ChecksumMode,
) -> Vec<u8> {
    let (icmp_type, code, max_quote) = if src_ip.version == 4 {
        (
            ICMPV4_DEST_UNREACH,
            ICMPV4_CODE_PORT_UNREACH,
            (IPV4_HDR_LEN + 8).min(original_ip_packet.len()),
        )
    } else {
        (
            ICMPV6_DEST_UNREACH,
            ICMPV6_CODE_PORT_UNREACH,
            (IPV6_HDR_LEN + 64).min(original_ip_packet.len()),
        )
    };
    let quote = &original_ip_packet[..max_quote];
    let total = icmp_packet_len(src_ip.version, quote.len());
    let mut buf = vec![0u8; total];
    write_ip_icmp_into(
        &mut buf, src_ip, dst_ip, icmp_type, code, [0; 4], 0, 64, quote, csum,
    );
    buf
}
