//! UDP (RFC 768 / RFC 8200) wire parser and direct serializer for IPv4 & IPv6.

use crate::wire::checksum::{transport_checksum, udp_checksum};
use crate::wire::ip::{
    IP_PROTO_UDP, IPV4_HDR_LEN, IPV6_HDR_LEN, IpAddrBytes, ParsedIpPacket, parse_ip_packet,
    write_ipv4_header, write_ipv6_header,
};
use crate::wire::nic::ChecksumMode;

/// Fixed UDP header length in bytes.
pub const UDP_HDR_LEN: usize = 8;

/// Zero-copy parsed UDP datagram view.
#[derive(Copy, Clone, Debug)]
pub struct ParsedUdpDatagram<'a> {
    pub src_ip: IpAddrBytes,
    pub dst_ip: IpAddrBytes,
    pub src_port: u16,
    pub dst_port: u16,
    pub ttl: u8,
    pub dscp_ecn: u8,
    pub checksum: u16,
    pub payload: &'a [u8],
}

/// Parse a UDP datagram from an already-parsed IPv4/IPv6 packet.
#[inline]
pub fn parse_udp_from_ip<'a>(
    ip: &ParsedIpPacket<'a>,
    csum: ChecksumMode,
) -> Option<ParsedUdpDatagram<'a>> {
    if ip.protocol != IP_PROTO_UDP || ip.payload.len() < UDP_HDR_LEN {
        return None;
    }
    let udp = ip.payload;
    let udp_len = u16::from_be_bytes([udp[4], udp[5]]) as usize;
    if udp_len < UDP_HDR_LEN || udp_len > udp.len() {
        return None;
    }
    let seg = &udp[..udp_len];
    let checksum = u16::from_be_bytes([seg[6], seg[7]]);

    if csum == ChecksumMode::Software {
        if ip.version == 6 {
            // RFC 8200 §8.1: IPv6 UDP checksum of 0 is invalid and must be discarded.
            if checksum == 0 || transport_checksum(&ip.src_ip, &ip.dst_ip, IP_PROTO_UDP, seg) != 0 {
                return None;
            }
        } else if checksum != 0
            && transport_checksum(&ip.src_ip, &ip.dst_ip, IP_PROTO_UDP, seg) != 0
        {
            return None;
        }
    }

    Some(ParsedUdpDatagram {
        src_ip: ip.src_ip,
        dst_ip: ip.dst_ip,
        src_port: u16::from_be_bytes([seg[0], seg[1]]),
        dst_port: u16::from_be_bytes([seg[2], seg[3]]),
        ttl: ip.ttl,
        dscp_ecn: ip.dscp_ecn,
        checksum,
        payload: &seg[UDP_HDR_LEN..],
    })
}

/// Parse an IPv4/IPv6 + UDP packet in one call.
#[inline]
pub fn parse_ip_udp<'a>(frame: &'a [u8], csum: ChecksumMode) -> Option<ParsedUdpDatagram<'a>> {
    let ip = parse_ip_packet(frame, csum)?;
    parse_udp_from_ip(&ip, csum)
}

/// Total wire length of an IP + UDP datagram.
#[inline]
pub const fn udp_packet_len(ip_version: u8, payload_len: usize) -> usize {
    let ip_hdr_len = if ip_version == 4 {
        IPV4_HDR_LEN
    } else {
        IPV6_HDR_LEN
    };
    ip_hdr_len + UDP_HDR_LEN + payload_len
}

/// Write an IPv4 or IPv6 + UDP packet directly into `dst` with default TOS/Traffic Class (`0`).
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn write_ip_udp_into(
    dst: &mut [u8],
    src_ip: &IpAddrBytes,
    dst_ip: &IpAddrBytes,
    src_port: u16,
    dst_port: u16,
    ipv4_id: u16,
    ttl: u8,
    payload: &[u8],
    csum: ChecksumMode,
) -> usize {
    write_ip_udp_with_tos_into(
        dst, src_ip, dst_ip, src_port, dst_port, ipv4_id, ttl, 0, payload, csum,
    )
}

/// Write an IPv4 or IPv6 + UDP packet directly into `dst` with explicit IPv4 TOS / IPv6 Traffic Class.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn write_ip_udp_with_tos_into(
    dst: &mut [u8],
    src_ip: &IpAddrBytes,
    dst_ip: &IpAddrBytes,
    src_port: u16,
    dst_port: u16,
    ipv4_id: u16,
    ttl: u8,
    dscp_ecn: u8,
    payload: &[u8],
    csum: ChecksumMode,
) -> usize {
    let ip_hdr_len = if src_ip.version == 4 {
        IPV4_HDR_LEN
    } else {
        IPV6_HDR_LEN
    };
    let udp_len = UDP_HDR_LEN + payload.len();
    let total_len = ip_hdr_len + udp_len;
    debug_assert_eq!(dst.len(), total_len);

    if src_ip.version == 4 {
        write_ipv4_header(
            &mut dst[..IPV4_HDR_LEN],
            src_ip,
            dst_ip,
            IP_PROTO_UDP,
            total_len,
            ipv4_id,
            true,
            ttl,
            dscp_ecn,
            csum,
        );
    } else {
        write_ipv6_header(
            &mut dst[..IPV6_HDR_LEN],
            src_ip,
            dst_ip,
            IP_PROTO_UDP,
            udp_len,
            ttl,
            dscp_ecn,
        );
    }

    let udp = &mut dst[ip_hdr_len..total_len];
    udp[0..2].copy_from_slice(&src_port.to_be_bytes());
    udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
    udp[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    udp[6] = 0;
    udp[7] = 0;
    udp[UDP_HDR_LEN..].copy_from_slice(payload);
    if csum == ChecksumMode::Software {
        let sum = udp_checksum(src_ip, dst_ip, udp);
        udp[6..8].copy_from_slice(&sum.to_be_bytes());
    }
    total_len
}

/// Convenience helper allocating a `Vec<u8>` IP+UDP datagram.
#[allow(clippy::too_many_arguments)]
pub fn build_ip_udp_vec(
    src_ip: &IpAddrBytes,
    dst_ip: &IpAddrBytes,
    src_port: u16,
    dst_port: u16,
    ipv4_id: u16,
    ttl: u8,
    payload: &[u8],
    csum: ChecksumMode,
) -> Vec<u8> {
    let total = udp_packet_len(src_ip.version, payload.len());
    let mut buf = vec![0u8; total];
    write_ip_udp_into(
        &mut buf, src_ip, dst_ip, src_port, dst_port, ipv4_id, ttl, payload, csum,
    );
    buf
}
