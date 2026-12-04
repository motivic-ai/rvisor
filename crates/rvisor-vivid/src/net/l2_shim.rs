//! L2 Ethernet <-> L3 IP shim for virtio-net (ARP/NDP synthesis and frame encapsulation).

use super::{ETH_HDR_LEN, GATEWAY_MAC, VIRTIO_NET_HDR_LEN};

pub(super) const ETHERTYPE_IPV4: u16 = 0x0800;
pub(super) const ETHERTYPE_ARP: u16 = 0x0806;
pub(super) const ETHERTYPE_IPV6: u16 = 0x86dd;

const ARP_HTYPE_ETHERNET: u16 = 1;
pub(super) const ARP_OPER_REQUEST: u16 = 1;
pub(super) const ARP_OPER_REPLY: u16 = 2;
const ARP_PACKET_LEN: usize = 28;
pub(super) const ARP_FRAME_LEN: usize = ETH_HDR_LEN + ARP_PACKET_LEN;

const IPV4_MIN_HDR_LEN: usize = 20;
pub(super) const IPV6_HDR_LEN: usize = 40;
pub(super) const IPPROTO_ICMPV6: u8 = 58;
pub(super) const ICMPV6_TYPE_NS: u8 = 135;
pub(super) const ICMPV6_TYPE_NA: u8 = 136;
const ICMPV6_NS_MIN_LEN: usize = 24;
pub(super) const ICMPV6_NA_LEN: usize = 32; // 24-byte NA + 8-byte Target Link-Layer Address option
pub(super) const ICMPV6_NA_FLAGS_RSO: u32 = 0xe000_0000;
pub(super) const ICMPV6_OPT_TARGET_LLA: u8 = 2;

/// Disposition of a guest-transmitted virtio-net frame.
pub(super) enum TxAction<'a> {
    /// Enqueue a locally synthesized Ethernet control reply (ARP Reply or ICMPv6 NA).
    ControlReply(Vec<u8>),
    /// Forward a raw L3 IPv4 or IPv6 packet to the host switch.
    SendL3(&'a [u8]),
    /// Drop the frame locally.
    Drop,
}

/// Parses a raw guest TX buffer (`virtio_net_hdr_v1` + Ethernet II frame) and returns its action.
pub(super) fn classify_tx_frame(raw: &[u8]) -> TxAction<'_> {
    if raw.len() < VIRTIO_NET_HDR_LEN + ETH_HDR_LEN {
        return TxAction::Drop;
    }
    // Slice 1 negotiates neither CSUM nor GSO; drop frames requesting offloads.
    let hdr_flags = raw[0];
    let gso_type = raw[1];
    if hdr_flags != 0 || gso_type != 0 {
        return TxAction::Drop;
    }

    let eth = &raw[VIRTIO_NET_HDR_LEN..];
    let src_mac: [u8; 6] = [eth[6], eth[7], eth[8], eth[9], eth[10], eth[11]];
    let ethertype = u16::from_be_bytes([eth[12], eth[13]]);
    let payload = &eth[ETH_HDR_LEN..];

    match ethertype {
        ETHERTYPE_ARP => {
            synthesize_arp_reply(src_mac, payload).map_or(TxAction::Drop, TxAction::ControlReply)
        }
        ETHERTYPE_IPV4 => {
            if payload.len() >= IPV4_MIN_HDR_LEN && (payload[0] >> 4) == 4 {
                TxAction::SendL3(payload)
            } else {
                TxAction::Drop
            }
        }
        ETHERTYPE_IPV6 => {
            if payload.len() < IPV6_HDR_LEN || (payload[0] >> 4) != 6 {
                return TxAction::Drop;
            }
            if payload[6] == IPPROTO_ICMPV6
                && payload.len() >= IPV6_HDR_LEN + ICMPV6_NS_MIN_LEN
                && payload[IPV6_HDR_LEN] == ICMPV6_TYPE_NS
                && payload[IPV6_HDR_LEN + 1] == 0
            {
                return synthesize_ndp_na(src_mac, payload)
                    .map_or(TxAction::Drop, TxAction::ControlReply);
            }
            // Drop L2/IPv6 multicast (e.g. Router Solicitation, MLD) locally.
            if payload[24] == 0xff {
                return TxAction::Drop;
            }
            TxAction::SendL3(payload)
        }
        _ => TxAction::Drop,
    }
}

/// Encapsulates a pre-built Ethernet II control reply with a zero `virtio_net_hdr_v1` into `out`.
pub(super) fn wrap_rx_eth_frame(eth_frame: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(VIRTIO_NET_HDR_LEN + eth_frame.len());
    out.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
    out.extend_from_slice(eth_frame);
}

/// Validates a raw L3 IPv4/IPv6 packet and encapsulates it with `virtio_net_hdr_v1` + Ethernet II
/// headers into `out`. Returns `false` if `l3_packet` is not a valid IPv4 or IPv6 packet.
pub(super) fn wrap_rx_l3_packet(guest_mac: &[u8; 6], l3_packet: &[u8], out: &mut Vec<u8>) -> bool {
    let ethertype = match l3_packet.first().map(|b| b >> 4) {
        Some(4) if l3_packet.len() >= IPV4_MIN_HDR_LEN => ETHERTYPE_IPV4,
        Some(6) if l3_packet.len() >= IPV6_HDR_LEN => ETHERTYPE_IPV6,
        _ => return false,
    };
    out.clear();
    out.reserve(VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + l3_packet.len());
    out.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
    out.extend_from_slice(guest_mac);
    out.extend_from_slice(&GATEWAY_MAC);
    out.extend_from_slice(&ethertype.to_be_bytes());
    out.extend_from_slice(l3_packet);
    true
}

/// Synthesizes a 42-byte Ethernet ARP Reply for a valid IPv4-over-Ethernet ARP Request.
fn synthesize_arp_reply(src_mac: [u8; 6], arp: &[u8]) -> Option<Vec<u8>> {
    if arp.len() < ARP_PACKET_LEN {
        return None;
    }
    let htype = u16::from_be_bytes([arp[0], arp[1]]);
    let ptype = u16::from_be_bytes([arp[2], arp[3]]);
    let hlen = arp[4];
    let plen = arp[5];
    let oper = u16::from_be_bytes([arp[6], arp[7]]);
    if htype != ARP_HTYPE_ETHERNET
        || ptype != ETHERTYPE_IPV4
        || hlen != 6
        || plen != 4
        || oper != ARP_OPER_REQUEST
    {
        return None;
    }
    let sha = &arp[8..14];
    let spa = &arp[14..18];
    let tpa = &arp[24..28];
    // Ignore probe/gratuitous ARP where target IP is unspecified or equals sender IP.
    if tpa == [0u8; 4] || tpa == spa {
        return None;
    }

    let mut frame = vec![0u8; ARP_FRAME_LEN];
    // Ethernet header
    frame[0..6].copy_from_slice(&src_mac);
    frame[6..12].copy_from_slice(&GATEWAY_MAC);
    frame[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
    // ARP payload
    frame[14..16].copy_from_slice(&ARP_HTYPE_ETHERNET.to_be_bytes());
    frame[16..18].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
    frame[18] = 6;
    frame[19] = 4;
    frame[20..22].copy_from_slice(&ARP_OPER_REPLY.to_be_bytes());
    frame[22..28].copy_from_slice(&GATEWAY_MAC);
    frame[28..32].copy_from_slice(tpa);
    frame[32..38].copy_from_slice(sha);
    frame[38..42].copy_from_slice(spa);
    Some(frame)
}

/// Synthesizes an Ethernet + IPv6 + ICMPv6 Neighbor Advertisement for a non-DAD Neighbor
/// Solicitation.
///
/// DAD (Duplicate Address Detection, `src_ip == ::`) is silently ignored so Linux does not mark
/// its own IPv6 address `dadfailed`.
fn synthesize_ndp_na(src_mac: [u8; 6], ipv6: &[u8]) -> Option<Vec<u8>> {
    if ipv6.len() < IPV6_HDR_LEN + ICMPV6_NS_MIN_LEN {
        return None;
    }
    let src_ip = &ipv6[8..24];
    if src_ip == [0u8; 16] {
        // DAD Neighbor Solicitation: MUST NOT reply.
        return None;
    }
    let target_ip = &ipv6[IPV6_HDR_LEN + 8..IPV6_HDR_LEN + 24];
    if target_ip[0] == 0xff {
        // RFC 4861 §7.1.1: Target Address must not be a multicast address.
        return None;
    }

    let total_len = ETH_HDR_LEN + IPV6_HDR_LEN + ICMPV6_NA_LEN;
    let mut frame = vec![0u8; total_len];

    // Ethernet header (0..14)
    frame[0..6].copy_from_slice(&src_mac);
    frame[6..12].copy_from_slice(&GATEWAY_MAC);
    frame[12..14].copy_from_slice(&ETHERTYPE_IPV6.to_be_bytes());

    // IPv6 header (14..54)
    let v6 = &mut frame[ETH_HDR_LEN..ETH_HDR_LEN + IPV6_HDR_LEN];
    v6[0] = 0x60;
    v6[4..6].copy_from_slice(&(ICMPV6_NA_LEN as u16).to_be_bytes());
    v6[6] = IPPROTO_ICMPV6;
    v6[7] = 255; // RFC 4861 requires hop limit = 255
    v6[8..24].copy_from_slice(target_ip);
    v6[24..40].copy_from_slice(src_ip);

    // ICMPv6 Neighbor Advertisement (54..86)
    let icmp_start = ETH_HDR_LEN + IPV6_HDR_LEN;
    let icmp = &mut frame[icmp_start..icmp_start + ICMPV6_NA_LEN];
    icmp[0] = ICMPV6_TYPE_NA;
    icmp[1] = 0;
    // icmp[2..4] = checksum (filled below)
    icmp[4..8].copy_from_slice(&ICMPV6_NA_FLAGS_RSO.to_be_bytes());
    icmp[8..24].copy_from_slice(target_ip);
    // Option: Target Link-Layer Address (type=2, length=1 unit of 8 bytes, MAC=GATEWAY_MAC)
    icmp[24] = ICMPV6_OPT_TARGET_LLA;
    icmp[25] = 1;
    icmp[26..32].copy_from_slice(&GATEWAY_MAC);

    let csum = icmpv6_checksum(target_ip, src_ip, icmp);
    icmp[2..4].copy_from_slice(&csum.to_be_bytes());

    Some(frame)
}

/// Computes the RFC 4443 ICMPv6 checksum over the IPv6 pseudo-header and ICMPv6 payload.
pub(super) fn icmpv6_checksum(src_ip: &[u8], dst_ip: &[u8], icmpv6: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let add_slice = |acc: &mut u32, bytes: &[u8]| {
        let (chunks, remainder) = bytes.as_chunks::<2>();
        for &chunk in chunks {
            *acc += u32::from(u16::from_be_bytes(chunk));
        }
        if let Some(&last) = remainder.first() {
            *acc += u32::from(u16::from_be_bytes([last, 0]));
        }
    };

    add_slice(&mut sum, src_ip);
    add_slice(&mut sum, dst_ip);
    add_slice(&mut sum, &(icmpv6.len() as u32).to_be_bytes());
    add_slice(&mut sum, &[0, 0, 0, IPPROTO_ICMPV6]);
    add_slice(&mut sum, icmpv6);

    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_arp_tx(spa: [u8; 4], tpa: [u8; 4]) -> Vec<u8> {
        let mut buf = vec![0u8; VIRTIO_NET_HDR_LEN + ARP_FRAME_LEN];
        let eth = &mut buf[VIRTIO_NET_HDR_LEN..];
        eth[0..6].copy_from_slice(&[0xff; 6]);
        eth[6..12].copy_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        eth[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
        let arp = &mut eth[ETH_HDR_LEN..];
        arp[0..2].copy_from_slice(&ARP_HTYPE_ETHERNET.to_be_bytes());
        arp[2..4].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        arp[4] = 6;
        arp[5] = 4;
        arp[6..8].copy_from_slice(&ARP_OPER_REQUEST.to_be_bytes());
        arp[8..14].copy_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        arp[14..18].copy_from_slice(&spa);
        arp[24..28].copy_from_slice(&tpa);
        buf
    }

    fn build_ipv6_tx(next_hdr: u8, src_ip: [u8; 16], dst_ip: [u8; 16], payload: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + IPV6_HDR_LEN + payload.len()];
        let eth = &mut buf[VIRTIO_NET_HDR_LEN..];
        eth[6..12].copy_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        eth[12..14].copy_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
        let v6 = &mut eth[ETH_HDR_LEN..];
        v6[0] = 0x60;
        v6[4..6].copy_from_slice(&(payload.len() as u16).to_be_bytes());
        v6[6] = next_hdr;
        v6[7] = 255;
        v6[8..24].copy_from_slice(&src_ip);
        v6[24..40].copy_from_slice(&dst_ip);
        v6[IPV6_HDR_LEN..].copy_from_slice(payload);
        buf
    }

    #[test]
    fn gratuitous_and_probe_arp_are_dropped() {
        let gratuitous = build_arp_tx([10, 0, 0, 2], [10, 0, 0, 2]);
        assert!(matches!(classify_tx_frame(&gratuitous), TxAction::Drop));

        let probe = build_arp_tx([10, 0, 0, 2], [0, 0, 0, 0]);
        assert!(matches!(classify_tx_frame(&probe), TxAction::Drop));

        let normal = build_arp_tx([10, 0, 0, 2], [10, 0, 0, 1]);
        assert!(matches!(
            classify_tx_frame(&normal),
            TxAction::ControlReply(_)
        ));
    }

    #[test]
    fn multicast_ndp_ns_and_ipv6_multicast_tx_are_dropped() {
        let src_ip = [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x02];
        let solicited_dst = [
            0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01, 0xff, 0, 0, 0x01,
        ];

        // NDP NS with multicast target IP (`ff02::1`) must be dropped per RFC 4861 §7.1.1.
        let mut ns = vec![0u8; ICMPV6_NS_MIN_LEN];
        ns[0] = ICMPV6_TYPE_NS;
        ns[8..24].copy_from_slice(&[0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01]);
        let ns_frame = build_ipv6_tx(IPPROTO_ICMPV6, src_ip, solicited_dst, &ns);
        assert!(matches!(classify_tx_frame(&ns_frame), TxAction::Drop));

        // Non-NS IPv6 multicast TX (e.g. Router Solicitation, type 133) must be dropped.
        let mut rs = vec![0u8; 8];
        rs[0] = 133;
        let all_routers = [0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x02];
        let rs_frame = build_ipv6_tx(IPPROTO_ICMPV6, src_ip, all_routers, &rs);
        assert!(matches!(classify_tx_frame(&rs_frame), TxAction::Drop));
    }
}
