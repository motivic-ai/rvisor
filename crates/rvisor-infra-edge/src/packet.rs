//! Zero-allocation IPv4, IPv6, TCP/UDP, and ICMPv4 packet inspection for stateless edge routing.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub const IPPROTO_ICMP: u8 = 1;
pub const IPPROTO_TCP: u8 = 6;
pub const IPPROTO_UDP: u8 = 17;
pub const IPPROTO_ICMPV6: u8 = 58;
pub const IPPROTO_IPV6_FRAG: u8 = 44;

pub const ICMP_ECHO_REPLY: u8 = 0;
pub const ICMP_DEST_UNREACHABLE: u8 = 3;
pub const ICMP_ECHO_REQUEST: u8 = 8;
pub const ICMP_TIME_EXCEEDED: u8 = 11;
pub const ICMP_PARAM_PROBLEM: u8 = 12;

/// ICMP Destination Unreachable code for Fragmentation Needed (PMTUD).
pub const ICMP_CODE_FRAG_NEEDED: u8 = 4;

/// L4 transport key extracted from an IPv4 packet or quoted ICMP error.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Ipv4TransportInfo {
    /// TCP or UDP header with `(src_port, dst_port)`.
    Ports {
        protocol: u8,
        src_port: u16,
        dst_port: u16,
    },
    /// ICMP Echo Request or Echo Reply with its 16-bit identifier.
    IcmpEcho {
        icmp_type: u8,
        icmp_code: u8,
        id: u16,
    },
    /// ICMP error (Dest Unreachable / Time Exceeded / Parameter Problem) with parsed quoted inner header.
    IcmpError {
        icmp_type: u8,
        icmp_code: u8,
        next_hop_mtu: u16,
        inner_src_ip: Ipv4Addr,
        inner_dst_ip: Ipv4Addr,
        inner_protocol: u8,
        /// The sandbox's public port (TCP/UDP `inner_src_port`) or ICMP Echo `inner_id`.
        inner_source_port_or_id: u16,
    },
    /// Non-first IPv4 fragment (`fragment_offset > 0`): carries no L4 header.
    NonFirstFragment { protocol: u8, fragment_offset: u16 },
    /// Other protocol not carrying TCP/UDP/ICMP return keys.
    Other { protocol: u8 },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Ipv6TransportInfo {
    Tcp { flags: u8 },
    Icmpv6 { icmp_type: u8, quotes_request: bool },
    Other,
}

impl Ipv6TransportInfo {
    pub(crate) fn is_edge_ingress_reply(self) -> bool {
        const SYN: u8 = 0x02;
        const ACK: u8 = 0x10;
        match self {
            Self::Tcp { flags } => flags & (SYN | ACK) != SYN,
            Self::Icmpv6 {
                icmp_type: 1..=4,
                quotes_request: true,
            } => true,
            _ => false,
        }
    }
}

/// Parsed IP packet summary produced without heap allocation.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ParsedPacket {
    Ipv4 {
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        is_fragmented: bool,
        transport: Ipv4TransportInfo,
    },
    Ipv6 {
        src_ip: Ipv6Addr,
        dst_ip: Ipv6Addr,
        is_fragmented: bool,
        next_header: u8,
        transport: Ipv6TransportInfo,
    },
}

impl ParsedPacket {
    /// Destination IP address of the outer IP header.
    #[inline]
    pub const fn dst_ip(&self) -> IpAddr {
        match *self {
            Self::Ipv4 { dst_ip, .. } => IpAddr::V4(dst_ip),
            Self::Ipv6 { dst_ip, .. } => IpAddr::V6(dst_ip),
        }
    }

    /// Source IP address of the outer IP header.
    #[inline]
    pub const fn src_ip(&self) -> IpAddr {
        match *self {
            Self::Ipv4 { src_ip, .. } => IpAddr::V4(src_ip),
            Self::Ipv6 { src_ip, .. } => IpAddr::V6(src_ip),
        }
    }

    /// Returns `true` if this packet is an IPv4 or IPv6 fragment.
    #[inline]
    pub const fn is_fragmented(&self) -> bool {
        match *self {
            Self::Ipv4 { is_fragmented, .. } | Self::Ipv6 { is_fragmented, .. } => is_fragmented,
        }
    }
}

/// Errors returned when a raw IP packet is malformed or truncated.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PacketParseError {
    TooShort,
    InvalidVersion(u8),
    InvalidIhl,
    InvalidTotalLength,
    TruncatedTransport,
    InvalidQuotedIcmpHeader,
}

/// Parse an IPv4 or IPv6 packet slice into routing metadata without allocating.
#[inline]
pub fn parse_ip_packet(pkt: &[u8]) -> Result<ParsedPacket, PacketParseError> {
    if pkt.is_empty() {
        return Err(PacketParseError::TooShort);
    }
    match pkt[0] >> 4 {
        4 => parse_ipv4(pkt),
        6 => parse_ipv6(pkt),
        v => Err(PacketParseError::InvalidVersion(v)),
    }
}

#[inline]
fn parse_ipv4(pkt: &[u8]) -> Result<ParsedPacket, PacketParseError> {
    if pkt.len() < 20 {
        return Err(PacketParseError::TooShort);
    }
    let ihl = ((pkt[0] & 0x0f) as usize) * 4;
    if ihl < 20 || pkt.len() < ihl {
        return Err(PacketParseError::InvalidIhl);
    }
    let total_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    if total_len < ihl || total_len > pkt.len() {
        return Err(PacketParseError::InvalidTotalLength);
    }

    let flags_frag = u16::from_be_bytes([pkt[6], pkt[7]]);
    let mf = (flags_frag & 0x2000) != 0;
    let fragment_offset = flags_frag & 0x1fff;
    let is_fragmented = mf || fragment_offset > 0;

    let protocol = pkt[9];
    let src_ip = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
    let dst_ip = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);

    if fragment_offset > 0 {
        return Ok(ParsedPacket::Ipv4 {
            src_ip,
            dst_ip,
            is_fragmented: true,
            transport: Ipv4TransportInfo::NonFirstFragment {
                protocol,
                fragment_offset,
            },
        });
    }

    let payload = &pkt[ihl..total_len];
    let transport = match protocol {
        IPPROTO_TCP | IPPROTO_UDP => {
            if payload.len() < 4 {
                return Err(PacketParseError::TruncatedTransport);
            }
            let src_port = u16::from_be_bytes([payload[0], payload[1]]);
            let dst_port = u16::from_be_bytes([payload[2], payload[3]]);
            Ipv4TransportInfo::Ports {
                protocol,
                src_port,
                dst_port,
            }
        }
        IPPROTO_ICMP => parse_icmpv4(payload)?,
        other => Ipv4TransportInfo::Other { protocol: other },
    };

    Ok(ParsedPacket::Ipv4 {
        src_ip,
        dst_ip,
        is_fragmented,
        transport,
    })
}

fn parse_icmpv4(icmp: &[u8]) -> Result<Ipv4TransportInfo, PacketParseError> {
    if icmp.len() < 8 {
        return Err(PacketParseError::TruncatedTransport);
    }
    let icmp_type = icmp[0];
    let icmp_code = icmp[1];

    match icmp_type {
        ICMP_ECHO_REPLY | ICMP_ECHO_REQUEST => {
            let id = u16::from_be_bytes([icmp[4], icmp[5]]);
            Ok(Ipv4TransportInfo::IcmpEcho {
                icmp_type,
                icmp_code,
                id,
            })
        }
        ICMP_DEST_UNREACHABLE | ICMP_TIME_EXCEEDED | ICMP_PARAM_PROBLEM => {
            let next_hop_mtu = u16::from_be_bytes([icmp[6], icmp[7]]);
            let quoted = &icmp[8..];
            if quoted.len() < 20 {
                return Err(PacketParseError::InvalidQuotedIcmpHeader);
            }
            if (quoted[0] >> 4) != 4 {
                return Err(PacketParseError::InvalidQuotedIcmpHeader);
            }
            let inner_ihl = ((quoted[0] & 0x0f) as usize) * 4;
            if inner_ihl < 20 || quoted.len() < inner_ihl + 8 {
                return Err(PacketParseError::InvalidQuotedIcmpHeader);
            }
            let inner_protocol = quoted[9];
            let inner_src_ip = Ipv4Addr::new(quoted[12], quoted[13], quoted[14], quoted[15]);
            let inner_dst_ip = Ipv4Addr::new(quoted[16], quoted[17], quoted[18], quoted[19]);
            let inner_l4 = &quoted[inner_ihl..];

            let inner_source_port_or_id = match inner_protocol {
                IPPROTO_TCP | IPPROTO_UDP => u16::from_be_bytes([inner_l4[0], inner_l4[1]]),
                IPPROTO_ICMP => {
                    let inner_icmp_type = inner_l4[0];
                    if inner_icmp_type == ICMP_ECHO_REQUEST || inner_icmp_type == ICMP_ECHO_REPLY {
                        u16::from_be_bytes([inner_l4[4], inner_l4[5]])
                    } else {
                        return Err(PacketParseError::InvalidQuotedIcmpHeader);
                    }
                }
                _ => return Err(PacketParseError::InvalidQuotedIcmpHeader),
            };

            Ok(Ipv4TransportInfo::IcmpError {
                icmp_type,
                icmp_code,
                next_hop_mtu,
                inner_src_ip,
                inner_dst_ip,
                inner_protocol,
                inner_source_port_or_id,
            })
        }
        _ => Ok(Ipv4TransportInfo::Other {
            protocol: IPPROTO_ICMP,
        }),
    }
}

#[inline]
fn parse_ipv6(pkt: &[u8]) -> Result<ParsedPacket, PacketParseError> {
    if pkt.len() < 40 {
        return Err(PacketParseError::TooShort);
    }
    let payload_len = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    if 40 + payload_len > pkt.len() {
        return Err(PacketParseError::InvalidTotalLength);
    }
    let next_header = pkt[6];
    let src_octets: [u8; 16] = pkt[8..24].try_into().unwrap();
    let dst_octets: [u8; 16] = pkt[24..40].try_into().unwrap();
    let is_fragmented = next_header == IPPROTO_IPV6_FRAG;
    let payload = &pkt[40..40 + payload_len];
    let transport = match next_header {
        IPPROTO_TCP if payload.len() >= 20 => {
            let header_len = usize::from(payload[12] >> 4) * 4;
            if (20..=payload.len()).contains(&header_len) {
                Ipv6TransportInfo::Tcp { flags: payload[13] }
            } else {
                Ipv6TransportInfo::Other
            }
        }
        IPPROTO_ICMPV6 if payload.len() >= 8 => {
            let quote = &payload[8..];
            Ipv6TransportInfo::Icmpv6 {
                icmp_type: payload[0],
                quotes_request: quote.len() >= 40
                    && quote[0] >> 4 == 6
                    && quote[8..24] == dst_octets
                    && quote[24..40] == src_octets
                    && !(quote.len() > 40
                        && quote[6] == IPPROTO_ICMPV6
                        && matches!(quote[40], 0..=127 | 137)),
            }
        }
        _ => Ipv6TransportInfo::Other,
    };
    Ok(ParsedPacket::Ipv6 {
        src_ip: Ipv6Addr::from(src_octets),
        dst_ip: Ipv6Addr::from(dst_octets),
        is_fragmented,
        next_header,
        transport,
    })
}

/// Compute the RFC 1071 Internet checksum over `data`.
pub fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let (chunks, remainder) = data.as_chunks::<2>();
    for c in chunks {
        sum += u16::from_be_bytes(*c) as u32;
    }
    if let Some(&b) = remainder.first() {
        sum += (b as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Build a valid IPv4 packet with the given header fields and payload.
pub fn build_ipv4_packet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    protocol: u8,
    ident: u16,
    mf: bool,
    fragment_offset_8b: u16,
    payload: &[u8],
) -> Vec<u8> {
    let total_len = (20 + payload.len()) as u16;
    let flags_frag = (if mf { 0x2000 } else { 0 }) | (fragment_offset_8b & 0x1fff);
    let mut pkt = Vec::with_capacity(total_len as usize);
    pkt.push(0x45); // version=4, ihl=5
    pkt.push(0); // DSCP/ECN
    pkt.extend_from_slice(&total_len.to_be_bytes());
    pkt.extend_from_slice(&ident.to_be_bytes());
    pkt.extend_from_slice(&flags_frag.to_be_bytes());
    pkt.push(64); // TTL
    pkt.push(protocol);
    pkt.extend_from_slice(&[0, 0]); // checksum placeholder
    pkt.extend_from_slice(&src_ip.octets());
    pkt.extend_from_slice(&dst_ip.octets());
    let csum = internet_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&csum.to_be_bytes());
    pkt.extend_from_slice(payload);
    pkt
}

/// Build an IPv4 UDP packet.
pub fn build_ipv4_udp_packet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    body: &[u8],
) -> Vec<u8> {
    let udp_len = (8 + body.len()) as u16;
    let mut udp = Vec::with_capacity(udp_len as usize);
    udp.extend_from_slice(&src_port.to_be_bytes());
    udp.extend_from_slice(&dst_port.to_be_bytes());
    udp.extend_from_slice(&udp_len.to_be_bytes());
    udp.extend_from_slice(&[0, 0]); // UDP checksum optional in IPv4
    udp.extend_from_slice(body);
    build_ipv4_packet(src_ip, dst_ip, IPPROTO_UDP, 1, false, 0, &udp)
}

/// Build an IPv4 TCP packet (minimal 20-byte TCP header + body).
#[allow(clippy::too_many_arguments)]
pub fn build_ipv4_tcp_packet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    tcp_flags: u8,
    body: &[u8],
) -> Vec<u8> {
    let mut tcp = Vec::with_capacity(20 + body.len());
    tcp.extend_from_slice(&src_port.to_be_bytes());
    tcp.extend_from_slice(&dst_port.to_be_bytes());
    tcp.extend_from_slice(&seq.to_be_bytes());
    tcp.extend_from_slice(&ack.to_be_bytes());
    tcp.push(0x50); // data offset = 5 (20 bytes)
    tcp.push(tcp_flags);
    tcp.extend_from_slice(&65535u16.to_be_bytes()); // window
    tcp.extend_from_slice(&[0, 0]); // checksum
    tcp.extend_from_slice(&[0, 0]); // urgent ptr
    tcp.extend_from_slice(body);
    build_ipv4_packet(src_ip, dst_ip, IPPROTO_TCP, 1, false, 0, &tcp)
}

/// Build an IPv4 ICMP Echo Request or Echo Reply packet.
pub fn build_ipv4_icmp_echo(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    icmp_type: u8,
    id: u16,
    seq: u16,
    payload: &[u8],
) -> Vec<u8> {
    let mut icmp = Vec::with_capacity(8 + payload.len());
    icmp.push(icmp_type);
    icmp.push(0); // code
    icmp.extend_from_slice(&[0, 0]); // checksum
    icmp.extend_from_slice(&id.to_be_bytes());
    icmp.extend_from_slice(&seq.to_be_bytes());
    icmp.extend_from_slice(payload);
    let csum = internet_checksum(&icmp);
    icmp[2..4].copy_from_slice(&csum.to_be_bytes());
    build_ipv4_packet(src_ip, dst_ip, IPPROTO_ICMP, 1, false, 0, &icmp)
}

/// Build an IPv4 ICMP Error packet quoting `quoted_inner_ipv4` (at least IPv4 header + 8B L4).
pub fn build_ipv4_icmp_error(
    router_src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    icmp_type: u8,
    icmp_code: u8,
    next_hop_mtu: u16,
    quoted_inner_ipv4: &[u8],
) -> Vec<u8> {
    let quote_len = quoted_inner_ipv4.len().min(64);
    let mut icmp = Vec::with_capacity(8 + quote_len);
    icmp.push(icmp_type);
    icmp.push(icmp_code);
    icmp.extend_from_slice(&[0, 0]); // checksum
    icmp.extend_from_slice(&[0, 0]); // unused
    icmp.extend_from_slice(&next_hop_mtu.to_be_bytes());
    icmp.extend_from_slice(&quoted_inner_ipv4[..quote_len]);
    let csum = internet_checksum(&icmp);
    icmp[2..4].copy_from_slice(&csum.to_be_bytes());
    build_ipv4_packet(router_src_ip, dst_ip, IPPROTO_ICMP, 1, false, 0, &icmp)
}

/// Build a minimal IPv6 packet with the given payload.
pub fn build_ipv6_packet(
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    next_header: u8,
    payload: &[u8],
) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(40 + payload.len());
    pkt.extend_from_slice(&[0x60, 0x00, 0x00, 0x00]); // version 6
    pkt.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    pkt.push(next_header);
    pkt.push(64); // hop limit
    pkt.extend_from_slice(&src_ip.octets());
    pkt.extend_from_slice(&dst_ip.octets());
    pkt.extend_from_slice(payload);
    pkt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tcp_icmp_echo_and_icmp_error_quoted_header() {
        let public_ip = Ipv4Addr::new(198, 51, 100, 10);
        let remote_ip = Ipv4Addr::new(203, 0, 113, 5);
        let router_ip = Ipv4Addr::new(203, 0, 113, 1);

        let outbound_tcp =
            build_ipv4_tcp_packet(public_ip, remote_ip, 2048, 443, 1, 0, 0x02, b"hi");
        let icmp_frag_needed = build_ipv4_icmp_error(
            router_ip,
            public_ip,
            ICMP_DEST_UNREACHABLE,
            ICMP_CODE_FRAG_NEEDED,
            1400,
            &outbound_tcp,
        );

        let parsed = parse_ip_packet(&icmp_frag_needed).unwrap();
        assert_eq!(
            parsed,
            ParsedPacket::Ipv4 {
                src_ip: router_ip,
                dst_ip: public_ip,
                is_fragmented: false,
                transport: Ipv4TransportInfo::IcmpError {
                    icmp_type: ICMP_DEST_UNREACHABLE,
                    icmp_code: ICMP_CODE_FRAG_NEEDED,
                    next_hop_mtu: 1400,
                    inner_src_ip: public_ip,
                    inner_dst_ip: remote_ip,
                    inner_protocol: IPPROTO_TCP,
                    inner_source_port_or_id: 2048,
                },
            }
        );

        let echo_reply =
            build_ipv4_icmp_echo(remote_ip, public_ip, ICMP_ECHO_REPLY, 2055, 1, b"ping");
        assert_eq!(
            parse_ip_packet(&echo_reply).unwrap(),
            ParsedPacket::Ipv4 {
                src_ip: remote_ip,
                dst_ip: public_ip,
                is_fragmented: false,
                transport: Ipv4TransportInfo::IcmpEcho {
                    icmp_type: ICMP_ECHO_REPLY,
                    icmp_code: 0,
                    id: 2055,
                },
            }
        );
    }

    #[test]
    fn identifies_non_first_ipv4_fragment() {
        let pkt = build_ipv4_packet(
            Ipv4Addr::new(203, 0, 113, 9),
            Ipv4Addr::new(198, 51, 100, 10),
            IPPROTO_UDP,
            0x1234,
            false,
            185,
            &[0xaa; 64],
        );
        assert!(matches!(
            parse_ip_packet(&pkt).unwrap(),
            ParsedPacket::Ipv4 {
                is_fragmented: true,
                transport: Ipv4TransportInfo::NonFirstFragment {
                    protocol: IPPROTO_UDP,
                    fragment_offset: 185,
                },
                ..
            }
        ));
    }
}
