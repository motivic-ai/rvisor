//! Fast 64-bit word-folded RFC 1071 ones-complement checksums, scatter-gather
//! streaming accumulation, and RFC 1624 incremental checksum updates for NAT.

use crate::wire::ip::{IP_PROTO_ICMPV6, IP_PROTO_TCP, IP_PROTO_UDP, IpAddrBytes};

/// Streaming RFC 1071 checksum accumulator with 64-bit word folding.
///
/// Accumulates in canonical big-endian 16-bit ones-complement lane order while
/// processing inner loops in 32-byte / 8-byte native-endian `u64` chunks inside
/// `u128` (zero per-word carry branches, single byte-swap per slice on little-endian).
#[derive(Copy, Clone, Debug, Default)]
pub struct ChecksumAccum {
    sum: u128,
    odd: bool,
}

impl ChecksumAccum {
    #[inline]
    pub const fn new() -> Self {
        Self { sum: 0, odd: false }
    }

    #[inline]
    pub fn add_u16_be(&mut self, val: u16) {
        if !self.odd {
            self.sum += val as u128;
        } else {
            let b = val.to_be_bytes();
            self.sum += b[0] as u128;
            self.sum += (b[1] as u128) << 8;
        }
    }

    #[inline]
    pub fn add_u32_be(&mut self, val: u32) {
        if !self.odd {
            self.sum += (val >> 16) as u128;
            self.sum += (val & 0xffff) as u128;
        } else {
            self.add_slice(&val.to_be_bytes());
        }
    }

    /// Accumulate an arbitrary byte slice using 64-bit word-folded chunks.
    #[inline]
    pub fn add_slice(&mut self, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.odd {
            self.sum += data[0] as u128;
            data = &data[1..];
            self.odd = false;
            if data.is_empty() {
                return;
            }
        }

        // Fast SIMD-friendly native-endian 32->64-bit word folding (byte-order invariant
        // per RFC 1071 §2(B)): 4 independent u64 lanes auto-vectorize to SSE2/AVX2/NEON
        // without carry branches or overflow (bounded by <= 16 MiB outer blocks).
        let mut local: u128 = 0;
        let (chunks32, rem32) = data.as_chunks::<32>();
        for block in chunks32.chunks(524_288) {
            let mut acc = [0u64; 4];
            for c in block {
                let w0 = u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) as u64;
                let w1 = u32::from_ne_bytes([c[4], c[5], c[6], c[7]]) as u64;
                let w2 = u32::from_ne_bytes([c[8], c[9], c[10], c[11]]) as u64;
                let w3 = u32::from_ne_bytes([c[12], c[13], c[14], c[15]]) as u64;
                let w4 = u32::from_ne_bytes([c[16], c[17], c[18], c[19]]) as u64;
                let w5 = u32::from_ne_bytes([c[20], c[21], c[22], c[23]]) as u64;
                let w6 = u32::from_ne_bytes([c[24], c[25], c[26], c[27]]) as u64;
                let w7 = u32::from_ne_bytes([c[28], c[29], c[30], c[31]]) as u64;
                acc[0] += w0 + w4;
                acc[1] += w1 + w5;
                acc[2] += w2 + w6;
                acc[3] += w3 + w7;
            }
            local += (acc[0] as u128) + (acc[1] as u128) + (acc[2] as u128) + (acc[3] as u128);
        }
        let (chunks8, rem8) = rem32.as_chunks::<8>();
        for c in chunks8 {
            local += u64::from_ne_bytes(*c) as u128;
        }
        let (chunks2, rem1) = rem8.as_chunks::<2>();
        for c in chunks2 {
            local += u16::from_ne_bytes(*c) as u128;
        }

        let mut folded = fold_u128_to_u16(local);
        #[cfg(target_endian = "little")]
        {
            folded = folded.swap_bytes();
        }
        self.sum += folded as u128;

        if let Some(&last) = rem1.first() {
            self.sum += (last as u128) << 8;
            self.odd = true;
        }
    }

    /// Add IPv4 or IPv6 transport pseudo-header (src IP, dst IP, protocol, transport length).
    #[inline]
    pub fn add_pseudo_header(
        &mut self,
        src: &IpAddrBytes,
        dst: &IpAddrBytes,
        proto: u8,
        transport_len: u32,
    ) {
        if src.version == 4 {
            self.add_slice(&src.bytes[..4]);
            self.add_slice(&dst.bytes[..4]);
            self.add_u16_be(proto as u16);
            self.add_u16_be(transport_len as u16);
        } else {
            self.add_slice(&src.bytes);
            self.add_slice(&dst.bytes);
            self.add_u32_be(transport_len);
            self.add_u32_be(proto as u32);
        }
    }

    /// Finalize into the 16-bit ones-complement Internet checksum.
    #[inline]
    pub fn finalize(self) -> u16 {
        !fold_u128_to_u16(self.sum)
    }

    /// Finalize for UDP: converts `0x0000` into `0xFFFF` per RFC 768 / RFC 8200.
    #[inline]
    pub fn finalize_udp(self) -> u16 {
        let c = self.finalize();
        if c == 0 { 0xffff } else { c }
    }
}

/// Branchless 5-step fold of any `u128` into a 16-bit ones-complement sum (`0..=0xFFFF`).
#[inline]
pub const fn fold_u128_to_u16(sum: u128) -> u16 {
    let s = (sum >> 64) + (sum & 0xffff_ffff_ffff_ffff);
    let s = (s >> 32) + (s & 0xffff_ffff);
    let s = (s >> 16) + (s & 0xffff);
    let s = (s >> 16) + (s & 0xffff);
    let s = (s >> 16) + (s & 0xffff);
    s as u16
}

/// Compute IPv4 header checksum (returns `0` when verifying a valid header).
#[inline]
pub fn ipv4_header_checksum(hdr: &[u8]) -> u16 {
    let mut acc = ChecksumAccum::new();
    acc.add_slice(hdr);
    acc.finalize()
}

/// Compute transport-layer checksum (TCP, UDP, ICMPv6) over pseudo-header + segment bytes.
#[inline]
pub fn transport_checksum(src: &IpAddrBytes, dst: &IpAddrBytes, proto: u8, segment: &[u8]) -> u16 {
    let mut acc = ChecksumAccum::new();
    acc.add_pseudo_header(src, dst, proto, segment.len() as u32);
    acc.add_slice(segment);
    acc.finalize()
}

/// Compute TCP checksum over pseudo-header + TCP segment.
#[inline]
pub fn tcp_checksum(src: &IpAddrBytes, dst: &IpAddrBytes, tcp_seg: &[u8]) -> u16 {
    transport_checksum(src, dst, IP_PROTO_TCP, tcp_seg)
}

/// Compute UDP checksum (returns `0xFFFF` when checksum evaluates to `0x0000`).
#[inline]
pub fn udp_checksum(src: &IpAddrBytes, dst: &IpAddrBytes, udp_seg: &[u8]) -> u16 {
    let mut acc = ChecksumAccum::new();
    acc.add_pseudo_header(src, dst, IP_PROTO_UDP, udp_seg.len() as u32);
    acc.add_slice(udp_seg);
    acc.finalize_udp()
}

/// Compute ICMPv4 checksum (no pseudo-header).
#[inline]
pub fn icmpv4_checksum(icmp_msg: &[u8]) -> u16 {
    let mut acc = ChecksumAccum::new();
    acc.add_slice(icmp_msg);
    acc.finalize()
}

/// Compute ICMPv6 checksum (includes IPv6 pseudo-header).
#[inline]
pub fn icmpv6_checksum(src: &IpAddrBytes, dst: &IpAddrBytes, icmp_msg: &[u8]) -> u16 {
    transport_checksum(src, dst, IP_PROTO_ICMPV6, icmp_msg)
}

/// RFC 1624 Eq. (3) incremental checksum update for a single 16-bit field change.
///
/// `HC' = ~(~HC + ~m + m')` (where arithmetic is ones-complement modulo `0xFFFF`).
#[inline]
pub const fn rfc1624_update_u16(old_csum: u16, old_val: u16, new_val: u16) -> u16 {
    let mut sum = (!old_csum as u32) + (!old_val as u32) + (new_val as u32);
    sum = (sum & 0xffff) + (sum >> 16);
    sum = (sum & 0xffff) + (sum >> 16);
    !(sum as u16)
}

/// RFC 1624 incremental checksum update for a 32-bit field change (e.g. IPv4 address).
#[inline]
pub const fn rfc1624_update_u32(old_csum: u16, old_val: u32, new_val: u32) -> u16 {
    let c1 = rfc1624_update_u16(old_csum, (old_val >> 16) as u16, (new_val >> 16) as u16);
    rfc1624_update_u16(c1, old_val as u16, new_val as u16)
}

/// RFC 1624 incremental update for a UDP checksum field: preserves `0x0000` ("no checksum"
/// in IPv4 UDP) and maps a computed `0x0000` result to `0xFFFF`.
#[inline]
pub const fn rfc1624_update_udp_u16(old_csum: u16, old_val: u16, new_val: u16) -> u16 {
    if old_csum == 0 {
        return 0;
    }
    let updated = rfc1624_update_u16(old_csum, old_val, new_val);
    if updated == 0 { 0xffff } else { updated }
}

/// RFC 1624 incremental update for a 32-bit field in a UDP packet.
#[inline]
pub const fn rfc1624_update_udp_u32(old_csum: u16, old_val: u32, new_val: u32) -> u16 {
    if old_csum == 0 {
        return 0;
    }
    let updated = rfc1624_update_u32(old_csum, old_val, new_val);
    if updated == 0 { 0xffff } else { updated }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_rfc1071(data: &[u8]) -> u16 {
        let mut sum = 0u64;
        let mut i = 0;
        while i + 1 < data.len() {
            sum += u16::from_be_bytes([data[i], data[i + 1]]) as u64;
            i += 2;
        }
        if i < data.len() {
            sum += (data[i] as u64) << 8;
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    #[test]
    fn fast_64bit_checksum_matches_reference_all_lengths_and_splits() {
        let buf: Vec<u8> = (0..520u32)
            .map(|i| ((i.wrapping_mul(131).wrapping_add(17)) & 0xff) as u8)
            .collect();
        for len in 0..=buf.len() {
            let expected = reference_rfc1071(&buf[..len]);
            let mut acc = ChecksumAccum::new();
            acc.add_slice(&buf[..len]);
            assert_eq!(acc.finalize(), expected, "mismatch at len={len}");
        }

        // Odd scatter-gather splits across arbitrary chunk boundaries.
        for split1 in [0, 1, 3, 7, 15, 31, 63, 127] {
            for split2 in [split1, split1 + 1, split1 + 5, split1 + 33, 200] {
                let mut acc = ChecksumAccum::new();
                acc.add_slice(&buf[..split1]);
                acc.add_slice(&buf[split1..split2]);
                acc.add_slice(&buf[split2..]);
                assert_eq!(
                    acc.finalize(),
                    reference_rfc1071(&buf),
                    "split mismatch ({split1}, {split2})"
                );
            }
        }

        // All-0xFF edge case.
        let ff = vec![0xffu8; 4097];
        let mut acc = ChecksumAccum::new();
        acc.add_slice(&ff);
        assert_eq!(acc.finalize(), reference_rfc1071(&ff));
    }

    #[test]
    fn rfc1624_incremental_update_matches_recomputation() {
        let mut hdr = [
            0x45, 0x00, 0x00, 0x3c, 0x1c, 0x46, 0x40, 0x00, 0x40, 0x06, 0x00, 0x00, 100, 64, 0, 2,
            1, 1, 1, 1,
        ];
        let c0 = ipv4_header_checksum(&hdr);
        hdr[10..12].copy_from_slice(&c0.to_be_bytes());
        assert_eq!(ipv4_header_checksum(&hdr), 0);

        let old_ip = u32::from_be_bytes([100, 64, 0, 2]);
        let new_ip = u32::from_be_bytes([198, 51, 100, 42]);
        let c1 = rfc1624_update_u32(c0, old_ip, new_ip);
        hdr[12..16].copy_from_slice(&new_ip.to_be_bytes());
        hdr[10..12].copy_from_slice(&c1.to_be_bytes());
        assert_eq!(ipv4_header_checksum(&hdr), 0);
    }
}
