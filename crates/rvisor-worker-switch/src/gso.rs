//! Inner TCP GSO segmentation (switch TX -> UDP tunnel) and RX GRO coalescing
//! (UDP tunnel -> warden RX ring).
//!
//! Host `UDP_SEGMENT` only slices outer UDP payloads and cannot rewrite inner
//! IP/TCP headers. When a 64 KiB inner TCP GSO frame leaves over a UDP tunnel,
//! [`segment_tcp_gso`] splits it into MSS-sized inner IPv4/IPv6 TCP segments
//! with valid IPv4 identification, lengths, TCP sequence numbers, flags
//! (`CWR` only on first segment, `PSH`/`FIN` only on final segment), and
//! RFC 1071 IP/TCP checksums.
//!
//! On tunnel RX, [`GroTable`] coalesces consecutive in-order segments for the
//! same 4-tuple up to 64 KiB before enqueueing into the warden's RX ring.

use std::collections::HashMap;
use std::net::IpAddr;

use crate::address::{
    IPPROTO_TCP, TransportMeta, ipv4_header_checksum, parse_ip_packet_with_gso, tcp_flags,
    transport_checksum_v4, transport_checksum_v6,
};
use crate::nic::{NicFrame, NicFrameFlags, VirtNicFrameHeader};

/// Default IPv4 TCP MSS used when a large frame omits `gso_mss`.
pub const DEFAULT_IPV4_MSS: u16 = 1460;

/// Default IPv6 TCP MSS used when a large frame omits `gso_mss`.
pub const DEFAULT_IPV6_MSS: u16 = 1440;

/// Maximum wire IPv4 total length for a coalesced GRO frame (`u16::MAX`).
pub const MAX_GRO_IPV4_TOTAL: usize = u16::MAX as usize;

/// Maximum wire IPv6 payload length for a coalesced GRO frame (`u16::MAX`).
pub const MAX_GRO_IPV6_PAYLOAD: usize = u16::MAX as usize;

/// Segment an inner IPv4 or IPv6 TCP frame into MSS-sized packets with valid
/// IP and TCP headers and RFC 1071 checksums.
///
/// Non-TCP packets, `SYN`/`RST` control packets, and packets whose TCP payload
/// already fits within `gso_mss` are returned as a single packet (still
/// finalizing checksums if `CSUM_TX_PARTIAL` was requested).
pub fn segment_tcp_gso(frame: &NicFrame) -> Vec<Vec<u8>> {
    let is_gso = frame.header.flags.is_gso() || frame.header.gso_mss > 0;
    let partial_csum = frame.header.flags.contains(NicFrameFlags::CSUM_TX_PARTIAL);
    segment_tcp_packet(&frame.payload, frame.header.gso_mss, is_gso, partial_csum)
}

/// Segment raw IPv4/IPv6 TCP packet bytes using `gso_mss`.
pub fn segment_tcp_packet(
    pkt: &[u8],
    gso_mss: u16,
    is_gso: bool,
    recompute_csum_if_single: bool,
) -> Vec<Vec<u8>> {
    let Some(parsed) = parse_ip_packet_with_gso(pkt, is_gso) else {
        return vec![pkt.to_vec()];
    };

    let TransportMeta::Tcp {
        seq: base_seq,
        flags: base_flags,
        hdr_len: tcp_hdr_len,
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        return vec![pkt.to_vec()];
    };

    // Never segment SYN or RST control packets.
    if (base_flags & (tcp_flags::SYN | tcp_flags::RST)) != 0 {
        return vec![finalize_single_tcp(pkt, parsed, recompute_csum_if_single)];
    }

    let mss = if gso_mss > 0 {
        gso_mss as usize
    } else if !is_gso {
        return vec![finalize_single_tcp(pkt, parsed, recompute_csum_if_single)];
    } else if parsed.is_v6 {
        DEFAULT_IPV6_MSS as usize
    } else {
        DEFAULT_IPV4_MSS as usize
    };

    if payload_len <= mss {
        return vec![finalize_single_tcp(
            pkt,
            parsed,
            recompute_csum_if_single || is_gso,
        )];
    }

    let ip_hdr = &pkt[..parsed.l4_offset];
    let tcp_hdr = &pkt[parsed.l4_offset..payload_offset];
    let tcp_payload = &pkt[payload_offset..payload_offset + payload_len];
    let base_ip_id = if !parsed.is_v6 {
        u16::from_be_bytes([ip_hdr[4], ip_hdr[5]])
    } else {
        0
    };

    let total_segs = payload_len.div_ceil(mss);
    let mut segments = Vec::with_capacity(total_segs);

    for (seg_idx, chunk) in tcp_payload.chunks(mss).enumerate() {
        let seg_offset = seg_idx * mss;
        let is_first = seg_idx == 0;
        let is_last = seg_idx + 1 == total_segs;

        let seg_len = ip_hdr.len() + tcp_hdr_len + chunk.len();
        let mut seg = Vec::with_capacity(seg_len);
        seg.extend_from_slice(ip_hdr);
        seg.extend_from_slice(tcp_hdr);
        seg.extend_from_slice(chunk);

        // Update IP header length, IPv4 ID, and IPv4 header checksum.
        if parsed.is_v6 {
            let v6_plen = (tcp_hdr_len + chunk.len()) as u16;
            seg[4..6].copy_from_slice(&v6_plen.to_be_bytes());
        } else {
            let v4_tot = seg_len as u16;
            seg[2..4].copy_from_slice(&v4_tot.to_be_bytes());
            let next_id = base_ip_id.wrapping_add(seg_idx as u16);
            seg[4..6].copy_from_slice(&next_id.to_be_bytes());
            seg[10..12].copy_from_slice(&[0, 0]);
            let ip_csum = ipv4_header_checksum(&seg[..parsed.l4_offset]);
            seg[10..12].copy_from_slice(&ip_csum.to_be_bytes());
        }

        // Update TCP sequence number and flags.
        let seg_seq = base_seq.wrapping_add(seg_offset as u32);
        let l4 = parsed.l4_offset;
        seg[l4 + 4..l4 + 8].copy_from_slice(&seg_seq.to_be_bytes());

        let mut flags = base_flags;
        if !is_first {
            flags &= !tcp_flags::CWR;
        }
        if !is_last {
            flags &= !(tcp_flags::FIN | tcp_flags::PSH);
        }
        seg[l4 + 13] = flags;

        // Recompute TCP checksum (RFC 1071).
        seg[l4 + 16..l4 + 18].copy_from_slice(&[0, 0]);
        let tcp_csum = match (parsed.src_ip, parsed.dst_ip) {
            (IpAddr::V4(s), IpAddr::V4(d)) => {
                transport_checksum_v4(s, d, IPPROTO_TCP, &seg[l4..], 16)
            }
            (IpAddr::V6(s), IpAddr::V6(d)) => {
                transport_checksum_v6(s, d, IPPROTO_TCP, &seg[l4..], 16)
            }
            _ => 0,
        };
        seg[l4 + 16..l4 + 18].copy_from_slice(&tcp_csum.to_be_bytes());

        segments.push(seg);
    }

    segments
}

fn finalize_single_tcp(
    pkt: &[u8],
    parsed: crate::address::ParsedIpPacket,
    recompute: bool,
) -> Vec<u8> {
    let mut seg = pkt[..parsed.ip_total_len].to_vec();
    if !recompute {
        return seg;
    }
    let l4 = parsed.l4_offset;
    if parsed.is_v6 {
        if let Ok(v6_plen) = u16::try_from(seg.len() - l4) {
            seg[4..6].copy_from_slice(&v6_plen.to_be_bytes());
        }
    } else if let Ok(v4_tot) = u16::try_from(seg.len()) {
        seg[2..4].copy_from_slice(&v4_tot.to_be_bytes());
        seg[10..12].copy_from_slice(&[0, 0]);
        let ip_csum = ipv4_header_checksum(&seg[..l4]);
        seg[10..12].copy_from_slice(&ip_csum.to_be_bytes());
    }
    if seg.len() >= l4 + 20 {
        seg[l4 + 16..l4 + 18].copy_from_slice(&[0, 0]);
        let tcp_csum = match (parsed.src_ip, parsed.dst_ip) {
            (IpAddr::V4(s), IpAddr::V4(d)) => {
                transport_checksum_v4(s, d, IPPROTO_TCP, &seg[l4..], 16)
            }
            (IpAddr::V6(s), IpAddr::V6(d)) => {
                transport_checksum_v6(s, d, IPPROTO_TCP, &seg[l4..], 16)
            }
            _ => 0,
        };
        seg[l4 + 16..l4 + 18].copy_from_slice(&tcp_csum.to_be_bytes());
    }
    seg
}

// ============================================================================
// Tunnel RX GRO Coalescing
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct GroFlowKey {
    src_ip: IpAddr,
    dst_ip: IpAddr,
    src_port: u16,
    dst_port: u16,
}

struct GroBucket {
    header_prefix: Vec<u8>,
    is_v6: bool,
    src_ip: IpAddr,
    dst_ip: IpAddr,
    l4_offset: usize,
    tcp_hdr_len: usize,
    ttl: u8,
    next_seq: u32,
    ack: u32,
    window: u16,
    first_flags: u8,
    tail_flags: u8,
    tcp_options: Vec<u8>,
    payload: Vec<u8>,
    segment_count: u32,
    mss: u16,
    extra_flags: NicFrameFlags,
    order_id: u64,
}

impl GroBucket {
    fn into_nic_frame(self) -> NicFrame {
        let total_len = self.header_prefix.len() + self.payload.len();
        let mut pkt = Vec::with_capacity(total_len);
        pkt.extend_from_slice(&self.header_prefix);
        pkt.extend_from_slice(&self.payload);

        if self.segment_count > 1 {
            let l4 = self.l4_offset;
            if self.is_v6 {
                let v6_plen = (self.tcp_hdr_len + self.payload.len()) as u16;
                pkt[4..6].copy_from_slice(&v6_plen.to_be_bytes());
            } else {
                let v4_tot = total_len as u16;
                pkt[2..4].copy_from_slice(&v4_tot.to_be_bytes());
                pkt[10..12].copy_from_slice(&[0, 0]);
                let ip_csum = ipv4_header_checksum(&pkt[..l4]);
                pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());
            }

            pkt[l4 + 13] = self.first_flags | self.tail_flags;
            pkt[l4 + 16..l4 + 18].copy_from_slice(&[0, 0]);
            let tcp_csum = match (self.src_ip, self.dst_ip) {
                (IpAddr::V4(s), IpAddr::V4(d)) => {
                    transport_checksum_v4(s, d, IPPROTO_TCP, &pkt[l4..], 16)
                }
                (IpAddr::V6(s), IpAddr::V6(d)) => {
                    transport_checksum_v6(s, d, IPPROTO_TCP, &pkt[l4..], 16)
                }
                _ => 0,
            };
            pkt[l4 + 16..l4 + 18].copy_from_slice(&tcp_csum.to_be_bytes());

            let flags = self
                .extra_flags
                .union(NicFrameFlags::GRO_COALESCED)
                .union(NicFrameFlags::CSUM_RX_VERIFIED);
            NicFrame {
                header: VirtNicFrameHeader::new(flags, pkt.len() as u32, self.mss),
                payload: pkt,
            }
        } else {
            let flags = self.extra_flags.union(NicFrameFlags::CSUM_RX_VERIFIED);
            NicFrame {
                header: VirtNicFrameHeader::new(flags, pkt.len() as u32, 0),
                payload: pkt,
            }
        }
    }
}

/// Per-sandbox / per-batch GRO coalescing table for tunnel RX TCP segments.
///
/// Coalesces consecutive in-order segments for the same 4-tuple (matching
/// IP TTL, TCP ACK, window, and options, contiguous sequence number, and
/// compatible flags) up to 64 KiB, flushing immediately on `PSH`/`FIN`,
/// short tail segments, out-of-order packets, or [`flush_all`](Self::flush_all).
pub struct GroTable {
    buckets: HashMap<GroFlowKey, GroBucket>,
    max_flows: usize,
    next_order_id: u64,
}

impl Default for GroTable {
    fn default() -> Self {
        Self::new(64)
    }
}

impl GroTable {
    /// Create a new bounded GRO table supporting up to `max_flows` concurrent open flows.
    pub fn new(max_flows: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            max_flows: max_flows.max(1),
            next_order_id: 0,
        }
    }

    /// Feed a single received IP packet into the GRO table.
    ///
    /// Any completed frames (flushed buckets or non-coalesceable packets) are
    /// pushed into `out` in strict causal order.
    pub fn push(&mut self, pkt: Vec<u8>, extra_flags: NicFrameFlags, out: &mut Vec<NicFrame>) {
        let Some(parsed) = parse_ip_packet_with_gso(&pkt, false) else {
            out.push(NicFrame {
                header: VirtNicFrameHeader::new(extra_flags, pkt.len() as u32, 0),
                payload: pkt,
            });
            return;
        };

        let TransportMeta::Tcp {
            src_port,
            dst_port,
            seq,
            ack,
            flags,
            window,
            hdr_len: tcp_hdr_len,
            payload_offset,
            payload_len,
        } = parsed.transport
        else {
            out.push(NicFrame {
                header: VirtNicFrameHeader::new(extra_flags, pkt.len() as u32, 0),
                payload: pkt,
            });
            return;
        };

        let key = GroFlowKey {
            src_ip: parsed.src_ip,
            dst_ip: parsed.dst_ip,
            src_port,
            dst_port,
        };

        // Non-data or control-flag segments flush any buffered data for this flow first.
        if parsed.is_non_first_fragment
            || payload_len == 0
            || (flags & (tcp_flags::SYN | tcp_flags::RST | tcp_flags::URG)) != 0
        {
            if let Some(existing) = self.buckets.remove(&key) {
                out.push(existing.into_nic_frame());
            }
            out.push(NicFrame {
                header: VirtNicFrameHeader::new(extra_flags, pkt.len() as u32, 0),
                payload: pkt,
            });
            return;
        }

        let seg_options = &pkt[parsed.l4_offset + 20..payload_offset];
        let seg_payload = &pkt[payload_offset..payload_offset + payload_len];
        let is_push_or_fin = (flags & (tcp_flags::PSH | tcp_flags::FIN)) != 0;

        // Try appending to an existing open bucket for this 4-tuple.
        if let Some(bucket) = self.buckets.get_mut(&key) {
            let max_payload_cap = if bucket.is_v6 {
                MAX_GRO_IPV6_PAYLOAD - bucket.tcp_hdr_len
            } else {
                MAX_GRO_IPV4_TOTAL - bucket.header_prefix.len()
            };
            let fits_len = bucket.payload.len() + seg_payload.len() <= max_payload_cap;
            let can_coalesce = fits_len
                && bucket.next_seq == seq
                && bucket.ack == ack
                && bucket.window == window
                && bucket.ttl == parsed.ttl
                && bucket.extra_flags == extra_flags
                && bucket.tcp_options.as_slice() == seg_options
                && (flags & tcp_flags::CWR) == 0;

            if can_coalesce {
                bucket.payload.extend_from_slice(seg_payload);
                bucket.next_seq = bucket.next_seq.wrapping_add(seg_payload.len() as u32);
                bucket.segment_count += 1;
                bucket.tail_flags |= flags & (tcp_flags::PSH | tcp_flags::FIN);

                let short_tail = seg_payload.len() < bucket.mss as usize;
                if is_push_or_fin || short_tail {
                    let completed = self.buckets.remove(&key).unwrap();
                    out.push(completed.into_nic_frame());
                }
                return;
            }

            // Cannot coalesce (e.g. out-of-order, full, or changed ACK/window/options):
            // flush existing bucket first to preserve exact stream order.
            let completed = self.buckets.remove(&key).unwrap();
            out.push(completed.into_nic_frame());
        }

        // If this new segment already carries PSH or FIN, emit it immediately without buffering.
        if is_push_or_fin {
            out.push(NicFrame {
                header: VirtNicFrameHeader::new(
                    extra_flags.union(NicFrameFlags::CSUM_RX_VERIFIED),
                    pkt.len() as u32,
                    0,
                ),
                payload: pkt,
            });
            return;
        }

        // Bound active flow buckets by evicting the oldest if full.
        if self.buckets.len() >= self.max_flows
            && let Some(oldest_key) = self
                .buckets
                .iter()
                .min_by_key(|(_, b)| b.order_id)
                .map(|(k, _)| *k)
            && let Some(evicted) = self.buckets.remove(&oldest_key)
        {
            out.push(evicted.into_nic_frame());
        }

        let order_id = self.next_order_id;
        self.next_order_id += 1;

        self.buckets.insert(
            key,
            GroBucket {
                header_prefix: pkt[..payload_offset].to_vec(),
                is_v6: parsed.is_v6,
                src_ip: parsed.src_ip,
                dst_ip: parsed.dst_ip,
                l4_offset: parsed.l4_offset,
                tcp_hdr_len,
                ttl: parsed.ttl,
                next_seq: seq.wrapping_add(seg_payload.len() as u32),
                ack,
                window,
                first_flags: flags,
                tail_flags: 0,
                tcp_options: seg_options.to_vec(),
                payload: seg_payload.to_vec(),
                segment_count: 1,
                mss: seg_payload.len().min(u16::MAX as usize) as u16,
                extra_flags,
                order_id,
            },
        );
    }

    /// Flush all buffered coalesced frames in FIFO insertion order.
    pub fn flush_all(&mut self, out: &mut Vec<NicFrame>) {
        if self.buckets.is_empty() {
            return;
        }
        let mut drained: Vec<GroBucket> = self.buckets.drain().map(|(_, b)| b).collect();
        drained.sort_by_key(|b| b.order_id);
        for bucket in drained {
            out.push(bucket.into_nic_frame());
        }
    }

    /// Number of currently open coalescing flow buckets.
    pub fn pending_flows(&self) -> usize {
        self.buckets.len()
    }
}

#[cfg(test)]
#[path = "gso_test.rs"]
mod tests;
