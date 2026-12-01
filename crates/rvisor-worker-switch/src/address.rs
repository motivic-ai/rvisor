//! Deterministic sandbox IPv6 addressing, control-endpoint prefix separation,
//! IP/TCP/UDP/ICMP header parsing, and RFC 1071 Internet checksums.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_protocol::JobId;

/// IP protocol number for ICMPv4.
pub const IPPROTO_ICMP: u8 = 1;
/// IP protocol number for TCP.
pub const IPPROTO_TCP: u8 = 6;
/// IP protocol number for UDP.
pub const IPPROTO_UDP: u8 = 17;
/// IP protocol number for ICMPv6.
pub const IPPROTO_ICMPV6: u8 = 58;

/// Internal DNS suffix for sandbox IDs and tenant-scoped aliases.
pub const INTERNAL_DNS_SUFFIX: &str = "rvisor.internal";

/// Default `/48` ULA prefix for regional edge ingress addresses (`fd00:7276:0003::/48`).
pub const DEFAULT_EDGE_INGRESS_PREFIX: [u8; 6] = [0xfd, 0x00, 0x72, 0x76, 0x00, 0x03];

/// TCP header flag bits.
pub mod tcp_flags {
    pub const FIN: u8 = 0x01;
    pub const SYN: u8 = 0x02;
    pub const RST: u8 = 0x04;
    pub const PSH: u8 = 0x08;
    pub const ACK: u8 = 0x10;
    pub const URG: u8 = 0x20;
    pub const ECE: u8 = 0x40;
    pub const CWR: u8 = 0x80;
}

/// Addressing configuration for the virtual switch.
///
/// Each sandbox receives a deterministic bijective 128-bit IPv6 address:
/// `[private_prefix: 6 bytes][shard: 2 bytes BE][sequence: 8 bytes BE]`.
///
/// Control endpoints (exec/PTY) use a separate `/48` prefix (`control_prefix`)
/// routed exclusively from authenticated edges and never reachable from another
/// sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddressConfig {
    /// Configurable `/48` prefix for sandbox-to-sandbox private IPv6 addresses.
    pub private_prefix: [u8; 6],
    /// Separate `/48` prefix for sandbox control endpoints (exec/PTY).
    pub control_prefix: [u8; 6],
    /// Separate `/48` prefix for regional edge ingress addresses (edge-initiated connections).
    pub edge_ingress_prefix: [u8; 6],
    /// Switch DNS proxy IPv6 address (reachable on UDP/53 and TCP/53).
    pub dns_ipv6: Ipv6Addr,
    /// Switch DNS proxy IPv4 address (reachable on UDP/53 and TCP/53).
    pub dns_ipv4: Ipv4Addr,
    /// Fixed local IPv4 address assigned inside every sandbox before warden NAT.
    pub sandbox_local_ipv4: Ipv4Addr,
}

impl Default for AddressConfig {
    fn default() -> Self {
        Self {
            // fd00:7276:0000::/48 (aligned with rvisor-kernel-net DEFAULT_PRIVATE_PREFIX)
            private_prefix: [0xfd, 0x00, 0x72, 0x76, 0x00, 0x00],
            // fd00:7276:0001::/48 (aligned with rvisor-kernel-net & rvisor-infra-edge control prefix)
            control_prefix: [0xfd, 0x00, 0x72, 0x76, 0x00, 0x01],
            // fd00:7276:0003::/48 (aligned with rvisor-infra-edge DEFAULT_EDGE_INGRESS_PREFIX_48)
            edge_ingress_prefix: DEFAULT_EDGE_INGRESS_PREFIX,
            // fd00:7276:0002::53 (outside private, control & edge-ingress /48 prefixes so never collides with any JobId or edge)
            dns_ipv6: Ipv6Addr::new(0xfd00, 0x7276, 0x0002, 0, 0, 0, 0, 0x0053),
            // 100.64.0.53 (CGNAT range)
            dns_ipv4: Ipv4Addr::new(100, 64, 0, 53),
            // 100.64.0.2
            sandbox_local_ipv4: Ipv4Addr::new(100, 64, 0, 2),
        }
    }
}

impl AddressConfig {
    /// Validate that private, control, and edge-ingress prefixes are pairwise distinct
    /// and that `dns_ipv6` does not lie inside `edge_ingress_prefix`.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.private_prefix == self.control_prefix {
            return Err("private_prefix and control_prefix must be distinct /48 prefixes");
        }
        if self.private_prefix == self.edge_ingress_prefix {
            return Err("private_prefix and edge_ingress_prefix must be distinct /48 prefixes");
        }
        if self.control_prefix == self.edge_ingress_prefix {
            return Err("control_prefix and edge_ingress_prefix must be distinct /48 prefixes");
        }
        if self.is_edge_ingress_ipv6(self.dns_ipv6) {
            return Err("dns_ipv6 must not lie inside edge_ingress_prefix");
        }
        Ok(())
    }

    /// Deterministically derive a sandbox's bijective 128-bit private IPv6 address.
    #[inline]
    pub fn sandbox_ipv6(&self, id: JobId) -> Ipv6Addr {
        encode_prefix_job_id(self.private_prefix, id)
    }

    /// Decode a sandbox ID from an IPv6 address under `private_prefix`.
    #[inline]
    pub fn decode_sandbox_ipv6(&self, ip: Ipv6Addr) -> Option<JobId> {
        decode_prefix_job_id(self.private_prefix, ip)
    }

    /// Deterministically derive a sandbox's control-endpoint IPv6 address.
    #[inline]
    pub fn control_ipv6(&self, id: JobId) -> Ipv6Addr {
        encode_prefix_job_id(self.control_prefix, id)
    }

    /// Decode a sandbox ID from a control-endpoint IPv6 address under `control_prefix`.
    #[inline]
    pub fn decode_control_ipv6(&self, ip: Ipv6Addr) -> Option<JobId> {
        decode_prefix_job_id(self.control_prefix, ip)
    }

    /// Returns `true` if `ip` belongs to the control-endpoint `/48` prefix.
    #[inline]
    pub fn is_control_ipv6(&self, ip: Ipv6Addr) -> bool {
        ip.octets()[..6] == self.control_prefix
    }

    /// Returns `true` if `ip` belongs to the edge-ingress `/48` prefix.
    #[inline]
    pub fn is_edge_ingress_ipv6(&self, ip: Ipv6Addr) -> bool {
        ip.octets()[..6] == self.edge_ingress_prefix
    }

    /// Returns `true` if `ip` is one of the switch's DNS proxy listener addresses.
    #[inline]
    pub fn is_dns_proxy_ip(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => v4 == self.dns_ipv4,
            IpAddr::V6(v6) => v6 == self.dns_ipv6,
        }
    }
}

#[inline]
fn encode_prefix_job_id(prefix: [u8; 6], id: JobId) -> Ipv6Addr {
    let mut octets = [0u8; 16];
    octets[0..6].copy_from_slice(&prefix);
    octets[6..8].copy_from_slice(&id.shard.to_be_bytes());
    octets[8..16].copy_from_slice(&id.sequence.to_be_bytes());
    Ipv6Addr::from(octets)
}

#[inline]
fn decode_prefix_job_id(prefix: [u8; 6], ip: Ipv6Addr) -> Option<JobId> {
    let octets = ip.octets();
    if octets[0..6] != prefix {
        return None;
    }
    let shard = u16::from_be_bytes([octets[6], octets[7]]);
    let sequence = u64::from_be_bytes([
        octets[8], octets[9], octets[10], octets[11], octets[12], octets[13], octets[14],
        octets[15],
    ]);
    Some(JobId::new(shard, sequence))
}

/// Format a sandbox ID as `<shard>-<seq>.rvisor.internal`.
pub fn format_sandbox_internal_name(id: JobId) -> String {
    format!("{}-{}.{}", id.shard, id.sequence, INTERNAL_DNS_SUFFIX)
}

/// Parse `<shard>-<seq>` (decimal `u16`-`u64`) from a label prefix.
pub fn parse_job_id_label(label: &str) -> Option<JobId> {
    let (shard_s, seq_s) = label.split_once('-')?;
    if shard_s.is_empty() || seq_s.is_empty() {
        return None;
    }
    let shard = shard_s.parse::<u16>().ok()?;
    let sequence = seq_s.parse::<u64>().ok()?;
    Some(JobId::new(shard, sequence))
}

/// Parse a `/48` prefix specified as an IPv6 address string (taking its top 6 bytes).
pub fn parse_ipv6_prefix48(s: &str) -> Result<[u8; 6], String> {
    let trimmed = s.strip_suffix("/48").unwrap_or(s);
    let ip: Ipv6Addr = trimmed
        .parse()
        .map_err(|e| format!("invalid IPv6 /48 prefix `{s}`: {e}"))?;
    let mut prefix = [0u8; 6];
    prefix.copy_from_slice(&ip.octets()[..6]);
    Ok(prefix)
}

// ============================================================================
// RFC 1071 Internet Checksums
// ============================================================================

/// Accumulate 16-bit big-endian words from `data` into a 32-bit ones-complement sum.
#[inline]
pub fn checksum_accumulate(mut sum: u32, data: &[u8]) -> u32 {
    let (chunks, rem) = data.as_chunks::<2>();
    for &pair in chunks {
        sum += u16::from_be_bytes(pair) as u32;
    }
    if let Some(&last) = rem.first() {
        sum += (last as u32) << 8;
    }
    sum
}

/// Fold a 32-bit accumulator into a 16-bit RFC 1071 ones-complement checksum.
#[inline]
pub fn checksum_finalize(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Compute the RFC 1071 ones-complement checksum over `data`.
#[inline]
pub fn internet_checksum(data: &[u8]) -> u16 {
    checksum_finalize(checksum_accumulate(0, data))
}

/// Compute an IPv4 header checksum (ignoring the existing checksum field at bytes 10..12).
pub fn ipv4_header_checksum(hdr: &[u8]) -> u16 {
    debug_assert!(hdr.len() >= 20);
    let mut sum = checksum_accumulate(0, &hdr[..10]);
    sum = checksum_accumulate(sum, &hdr[12..]);
    checksum_finalize(sum)
}

/// Compute TCP or UDP checksum over an IPv4 pseudo-header + `transport_bytes`
/// (zeroing the checksum field at `csum_offset..csum_offset+2` during calculation).
pub fn transport_checksum_v4(
    src: Ipv4Addr,
    dst: Ipv4Addr,
    proto: u8,
    transport_bytes: &[u8],
    csum_offset: usize,
) -> u16 {
    let mut sum = 0u32;
    sum = checksum_accumulate(sum, &src.octets());
    sum = checksum_accumulate(sum, &dst.octets());
    sum += proto as u32;
    sum += transport_bytes.len() as u32;

    sum = accumulate_skipping_csum(sum, transport_bytes, csum_offset);
    let csum = checksum_finalize(sum);
    if proto == IPPROTO_UDP && csum == 0 {
        0xffff
    } else {
        csum
    }
}

/// Compute TCP or UDP checksum over an IPv6 pseudo-header + `transport_bytes`.
pub fn transport_checksum_v6(
    src: Ipv6Addr,
    dst: Ipv6Addr,
    next_hdr: u8,
    transport_bytes: &[u8],
    csum_offset: usize,
) -> u16 {
    let mut sum = 0u32;
    sum = checksum_accumulate(sum, &src.octets());
    sum = checksum_accumulate(sum, &dst.octets());
    let len_bytes = (transport_bytes.len() as u32).to_be_bytes();
    sum = checksum_accumulate(sum, &len_bytes);
    sum += next_hdr as u32;

    sum = accumulate_skipping_csum(sum, transport_bytes, csum_offset);
    let csum = checksum_finalize(sum);
    if next_hdr == IPPROTO_UDP && csum == 0 {
        0xffff
    } else {
        csum
    }
}

#[inline]
fn accumulate_skipping_csum(mut sum: u32, data: &[u8], csum_offset: usize) -> u32 {
    // csum_offset is always even (TCP: 16, UDP: 6), so splitting on it preserves 16-bit alignment.
    if csum_offset + 2 <= data.len() && csum_offset.is_multiple_of(2) {
        sum = checksum_accumulate(sum, &data[..csum_offset]);
        sum = checksum_accumulate(sum, &data[csum_offset + 2..]);
    } else {
        sum = checksum_accumulate(sum, data);
    }
    sum
}

/// Verify an IPv4 packet's header checksum.
pub fn verify_ipv4_header_checksum(pkt: &[u8]) -> bool {
    if pkt.len() < 20 || (pkt[0] >> 4) != 4 {
        return false;
    }
    let ihl = ((pkt[0] & 0x0f) as usize) * 4;
    if ihl < 20 || pkt.len() < ihl {
        return false;
    }
    internet_checksum(&pkt[..ihl]) == 0
}

/// Verify a TCP checksum inside an IPv4 or IPv6 packet.
pub fn verify_tcp_checksum(pkt: &[u8]) -> bool {
    let Some(parsed) = parse_ip_packet(pkt) else {
        return false;
    };
    if parsed.proto != IPPROTO_TCP {
        return false;
    }
    let l4 = &pkt[parsed.l4_offset..parsed.ip_total_len];
    if l4.len() < 20 {
        return false;
    }
    let expected = u16::from_be_bytes([l4[16], l4[17]]);
    let computed = match (parsed.src_ip, parsed.dst_ip) {
        (IpAddr::V4(s), IpAddr::V4(d)) => transport_checksum_v4(s, d, IPPROTO_TCP, l4, 16),
        (IpAddr::V6(s), IpAddr::V6(d)) => transport_checksum_v6(s, d, IPPROTO_TCP, l4, 16),
        _ => return false,
    };
    expected == computed
}

// ============================================================================
// Lightweight Zero-Copy IP / L4 Packet Parser
// ============================================================================

/// Parsed transport-layer metadata from an IP packet.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TransportMeta {
    Tcp {
        src_port: u16,
        dst_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        hdr_len: usize,
        payload_offset: usize,
        payload_len: usize,
    },
    Udp {
        src_port: u16,
        dst_port: u16,
        payload_offset: usize,
        payload_len: usize,
    },
    Icmp {
        icmp_type: u8,
        icmp_code: u8,
        /// Echo identifier (bytes 4..6) for Echo Request (8/128) or Echo Reply (0/129).
        echo_id: Option<u16>,
    },
    Other,
}

/// Parsed IPv4 or IPv6 packet metadata (borrows nothing; holds offsets into original buffer).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ParsedIpPacket {
    pub is_v6: bool,
    pub src_ip: IpAddr,
    pub dst_ip: IpAddr,
    pub proto: u8,
    pub ttl: u8,
    /// Offset where L4 header starts.
    pub l4_offset: usize,
    /// Effective total packet length (clamped to buffer length; supports GSO > 64 KiB).
    pub ip_total_len: usize,
    /// Non-zero for IPv4 fragments with fragment offset > 0.
    pub is_non_first_fragment: bool,
    pub transport: TransportMeta,
}

/// Parse an IPv4 or IPv6 packet (including oversized GSO frames where IP length
/// fields may be 0 or capped at the buffer length).
pub fn parse_ip_packet(pkt: &[u8]) -> Option<ParsedIpPacket> {
    parse_ip_packet_with_gso(pkt, false)
}

/// Parse an IPv4 or IPv6 packet, optionally treating oversized lengths as GSO.
pub fn parse_ip_packet_with_gso(pkt: &[u8], is_gso: bool) -> Option<ParsedIpPacket> {
    if pkt.is_empty() {
        return None;
    }
    let version = pkt[0] >> 4;
    match version {
        4 => parse_ipv4(pkt, is_gso),
        6 => parse_ipv6(pkt, is_gso),
        _ => None,
    }
}

fn parse_ipv4(pkt: &[u8], is_gso: bool) -> Option<ParsedIpPacket> {
    if pkt.len() < 20 {
        return None;
    }
    let ihl = ((pkt[0] & 0x0f) as usize) * 4;
    if ihl < 20 || pkt.len() < ihl {
        return None;
    }
    let wire_total = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    let ip_total_len = if is_gso || wire_total == 0 {
        pkt.len()
    } else if wire_total >= ihl && wire_total <= pkt.len() {
        wire_total
    } else {
        return None;
    };
    let frag_field = u16::from_be_bytes([pkt[6], pkt[7]]);
    let frag_offset = frag_field & 0x1fff;
    let is_non_first_fragment = frag_offset != 0;
    let ttl = pkt[8];
    let proto = pkt[9];
    let src_ip = IpAddr::V4(Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]));
    let dst_ip = IpAddr::V4(Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]));

    let transport = if is_non_first_fragment {
        TransportMeta::Other
    } else {
        parse_l4(pkt, ihl, ip_total_len, proto, false)
    };

    Some(ParsedIpPacket {
        is_v6: false,
        src_ip,
        dst_ip,
        proto,
        ttl,
        l4_offset: ihl,
        ip_total_len,
        is_non_first_fragment,
        transport,
    })
}

fn parse_ipv6(pkt: &[u8], is_gso: bool) -> Option<ParsedIpPacket> {
    if pkt.len() < 40 {
        return None;
    }
    let wire_payload = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let ip_total_len = if is_gso || wire_payload == 0 {
        pkt.len()
    } else if 40 + wire_payload <= pkt.len() {
        40 + wire_payload
    } else {
        return None;
    };
    let next_hdr = pkt[6];
    let ttl = pkt[7];
    let mut src_octets = [0u8; 16];
    let mut dst_octets = [0u8; 16];
    src_octets.copy_from_slice(&pkt[8..24]);
    dst_octets.copy_from_slice(&pkt[24..40]);
    let src_ip = IpAddr::V6(Ipv6Addr::from(src_octets));
    let dst_ip = IpAddr::V6(Ipv6Addr::from(dst_octets));

    let transport = parse_l4(pkt, 40, ip_total_len, next_hdr, true);

    Some(ParsedIpPacket {
        is_v6: true,
        src_ip,
        dst_ip,
        proto: next_hdr,
        ttl,
        l4_offset: 40,
        ip_total_len,
        is_non_first_fragment: false,
        transport,
    })
}

fn parse_l4(
    pkt: &[u8],
    l4_offset: usize,
    ip_total_len: usize,
    proto: u8,
    is_v6: bool,
) -> TransportMeta {
    let l4 = &pkt[l4_offset..ip_total_len];
    match proto {
        IPPROTO_TCP => {
            if l4.len() < 20 {
                return TransportMeta::Other;
            }
            let src_port = u16::from_be_bytes([l4[0], l4[1]]);
            let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
            let seq = u32::from_be_bytes([l4[4], l4[5], l4[6], l4[7]]);
            let ack = u32::from_be_bytes([l4[8], l4[9], l4[10], l4[11]]);
            let data_off = ((l4[12] >> 4) as usize) * 4;
            if data_off < 20 || data_off > l4.len() {
                return TransportMeta::Other;
            }
            let flags = l4[13];
            let window = u16::from_be_bytes([l4[14], l4[15]]);
            TransportMeta::Tcp {
                src_port,
                dst_port,
                seq,
                ack,
                flags,
                window,
                hdr_len: data_off,
                payload_offset: l4_offset + data_off,
                payload_len: l4.len() - data_off,
            }
        }
        IPPROTO_UDP => {
            if l4.len() < 8 {
                return TransportMeta::Other;
            }
            let src_port = u16::from_be_bytes([l4[0], l4[1]]);
            let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
            let udp_len = u16::from_be_bytes([l4[4], l4[5]]) as usize;
            let payload_len = if udp_len >= 8 && udp_len <= l4.len() {
                udp_len - 8
            } else {
                l4.len() - 8
            };
            TransportMeta::Udp {
                src_port,
                dst_port,
                payload_offset: l4_offset + 8,
                payload_len,
            }
        }
        IPPROTO_ICMP if !is_v6 => {
            if l4.len() < 4 {
                return TransportMeta::Other;
            }
            let icmp_type = l4[0];
            let icmp_code = l4[1];
            let echo_id = if (icmp_type == 8 || icmp_type == 0) && l4.len() >= 8 {
                Some(u16::from_be_bytes([l4[4], l4[5]]))
            } else {
                None
            };
            TransportMeta::Icmp {
                icmp_type,
                icmp_code,
                echo_id,
            }
        }
        IPPROTO_ICMPV6 if is_v6 => {
            if l4.len() < 4 {
                return TransportMeta::Other;
            }
            let icmp_type = l4[0];
            let icmp_code = l4[1];
            let echo_id = if (icmp_type == 128 || icmp_type == 129) && l4.len() >= 8 {
                Some(u16::from_be_bytes([l4[4], l4[5]]))
            } else {
                None
            };
            TransportMeta::Icmp {
                icmp_type,
                icmp_code,
                echo_id,
            }
        }
        _ => TransportMeta::Other,
    }
}

/// Build a complete IPv4 UDP packet with valid IPv4 header and UDP checksums.
pub fn build_ipv4_udp_packet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let total_len = 20 + udp_len;
    let mut pkt = vec![0u8; total_len];

    pkt[0] = 0x45; // IPv4, IHL=5
    pkt[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    pkt[6..8].copy_from_slice(&0x4000u16.to_be_bytes()); // DF
    pkt[8] = 64; // TTL
    pkt[9] = IPPROTO_UDP;
    pkt[12..16].copy_from_slice(&src_ip.octets());
    pkt[16..20].copy_from_slice(&dst_ip.octets());
    let ip_csum = ipv4_header_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    pkt[20..22].copy_from_slice(&src_port.to_be_bytes());
    pkt[22..24].copy_from_slice(&dst_port.to_be_bytes());
    pkt[24..26].copy_from_slice(&(udp_len as u16).to_be_bytes());
    pkt[28..].copy_from_slice(payload);
    let udp_csum = transport_checksum_v4(src_ip, dst_ip, IPPROTO_UDP, &pkt[20..], 6);
    pkt[26..28].copy_from_slice(&udp_csum.to_be_bytes());
    pkt
}

/// Build a complete IPv6 UDP packet with a valid UDP checksum.
pub fn build_ipv6_udp_packet(
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let mut pkt = vec![0u8; 40 + udp_len];

    pkt[0] = 0x60; // IPv6
    pkt[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    pkt[6] = IPPROTO_UDP;
    pkt[7] = 64; // Hop limit
    pkt[8..24].copy_from_slice(&src_ip.octets());
    pkt[24..40].copy_from_slice(&dst_ip.octets());

    pkt[40..42].copy_from_slice(&src_port.to_be_bytes());
    pkt[42..44].copy_from_slice(&dst_port.to_be_bytes());
    pkt[44..46].copy_from_slice(&(udp_len as u16).to_be_bytes());
    pkt[48..].copy_from_slice(payload);
    let udp_csum = transport_checksum_v6(src_ip, dst_ip, IPPROTO_UDP, &pkt[40..], 6);
    pkt[46..48].copy_from_slice(&udp_csum.to_be_bytes());
    pkt
}

/// Build a complete IPv4 TCP packet (supports GSO payloads > 64 KiB by writing `0`
/// in IPv4 `total_len` when exceeding `u16::MAX`).
#[allow(clippy::too_many_arguments)]
pub fn build_ipv4_tcp_packet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    payload: &[u8],
) -> Vec<u8> {
    let total_len = 20 + 20 + payload.len();
    let mut pkt = vec![0u8; total_len];

    pkt[0] = 0x45;
    let wire_tot = u16::try_from(total_len).unwrap_or(0);
    pkt[2..4].copy_from_slice(&wire_tot.to_be_bytes());
    pkt[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    pkt[8] = 64;
    pkt[9] = IPPROTO_TCP;
    pkt[12..16].copy_from_slice(&src_ip.octets());
    pkt[16..20].copy_from_slice(&dst_ip.octets());
    let ip_csum = ipv4_header_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    pkt[20..22].copy_from_slice(&src_port.to_be_bytes());
    pkt[22..24].copy_from_slice(&dst_port.to_be_bytes());
    pkt[24..28].copy_from_slice(&seq.to_be_bytes());
    pkt[28..32].copy_from_slice(&ack.to_be_bytes());
    pkt[32] = 0x50; // data offset = 5 (20 bytes)
    pkt[33] = flags;
    pkt[34..36].copy_from_slice(&window.to_be_bytes());
    pkt[40..].copy_from_slice(payload);

    if total_len <= u16::MAX as usize {
        let tcp_csum = transport_checksum_v4(src_ip, dst_ip, IPPROTO_TCP, &pkt[20..], 16);
        pkt[36..38].copy_from_slice(&tcp_csum.to_be_bytes());
    }
    pkt
}

/// Build a complete IPv6 TCP packet (supports GSO payloads > 64 KiB by writing `0`
/// in IPv6 `payload_len` when exceeding `u16::MAX`).
#[allow(clippy::too_many_arguments)]
pub fn build_ipv6_tcp_packet(
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    payload: &[u8],
) -> Vec<u8> {
    let l4_len = 20 + payload.len();
    let mut pkt = vec![0u8; 40 + l4_len];

    pkt[0] = 0x60;
    let wire_plen = u16::try_from(l4_len).unwrap_or(0);
    pkt[4..6].copy_from_slice(&wire_plen.to_be_bytes());
    pkt[6] = IPPROTO_TCP;
    pkt[7] = 64;
    pkt[8..24].copy_from_slice(&src_ip.octets());
    pkt[24..40].copy_from_slice(&dst_ip.octets());

    pkt[40..42].copy_from_slice(&src_port.to_be_bytes());
    pkt[42..44].copy_from_slice(&dst_port.to_be_bytes());
    pkt[44..48].copy_from_slice(&seq.to_be_bytes());
    pkt[48..52].copy_from_slice(&ack.to_be_bytes());
    pkt[52] = 0x50;
    pkt[53] = flags;
    pkt[54..56].copy_from_slice(&window.to_be_bytes());
    pkt[60..].copy_from_slice(payload);

    if l4_len <= u16::MAX as usize {
        let tcp_csum = transport_checksum_v6(src_ip, dst_ip, IPPROTO_TCP, &pkt[40..], 16);
        pkt[56..58].copy_from_slice(&tcp_csum.to_be_bytes());
    }
    pkt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_sandbox_address_is_bijective_and_separate_from_control() {
        let cfg = AddressConfig::default();
        assert!(cfg.validate().is_ok());

        let id = JobId::new(0x1234, 0x0102_0304_0506_0708);
        let priv_ip = cfg.sandbox_ipv6(id);
        let ctrl_ip = cfg.control_ipv6(id);

        assert_ne!(priv_ip, ctrl_ip);
        assert_eq!(cfg.decode_sandbox_ipv6(priv_ip), Some(id));
        assert_eq!(cfg.decode_control_ipv6(priv_ip), None);
        assert_eq!(cfg.decode_control_ipv6(ctrl_ip), Some(id));
        assert_eq!(cfg.decode_sandbox_ipv6(ctrl_ip), None);
        assert!(cfg.is_control_ipv6(ctrl_ip));
        assert!(!cfg.is_control_ipv6(priv_ip));

        let edge_ip = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
        assert!(cfg.is_edge_ingress_ipv6(edge_ip));
        assert!(!cfg.is_edge_ingress_ipv6(priv_ip));
        assert!(!cfg.is_edge_ingress_ipv6(ctrl_ip));
        assert!(!cfg.is_edge_ingress_ipv6(cfg.dns_ipv6));

        let mut dup_priv = cfg.clone();
        dup_priv.edge_ingress_prefix = dup_priv.private_prefix;
        assert!(dup_priv.validate().is_err());

        let mut dup_ctrl = cfg.clone();
        dup_ctrl.edge_ingress_prefix = dup_ctrl.control_prefix;
        assert!(dup_ctrl.validate().is_err());

        let mut dns_in_edge = cfg.clone();
        dns_in_edge.dns_ipv6 = edge_ip;
        assert!(dns_in_edge.validate().is_err());

        let mut edge_over_dns = cfg.clone();
        edge_over_dns.edge_ingress_prefix = [0xfd, 0x00, 0x72, 0x76, 0x00, 0x02];
        assert!(edge_over_dns.validate().is_err());
    }

    #[test]
    fn internal_name_round_trip() {
        let id = JobId::new(7, 987_654_321);
        let fqdn = format_sandbox_internal_name(id);
        assert_eq!(fqdn, "7-987654321.rvisor.internal");
        let label = fqdn.strip_suffix(".rvisor.internal").unwrap();
        assert_eq!(parse_job_id_label(label), Some(id));
        assert_eq!(parse_job_id_label("not-a-num"), None);
    }

    #[test]
    fn tcp_packet_checksum_verification() {
        let pkt4 = build_ipv4_tcp_packet(
            Ipv4Addr::new(198, 51, 100, 1),
            Ipv4Addr::new(203, 0, 113, 2),
            12345,
            443,
            1000,
            2000,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            b"hello world",
        );
        assert!(verify_ipv4_header_checksum(&pkt4));
        assert!(verify_tcp_checksum(&pkt4));

        let cfg = AddressConfig::default();
        let pkt6 = build_ipv6_tcp_packet(
            cfg.sandbox_ipv6(JobId::new(1, 1)),
            cfg.sandbox_ipv6(JobId::new(1, 2)),
            5000,
            8080,
            42,
            99,
            tcp_flags::ACK,
            32768,
            b"ipv6 payload",
        );
        assert!(verify_tcp_checksum(&pkt6));
    }
}
