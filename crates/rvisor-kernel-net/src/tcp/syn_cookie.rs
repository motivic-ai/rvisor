//! Stateless SYN cookies (RFC 4987) with MSS tier encoding and RFC 7323
//! timestamp-embedded Window Scale / SACK / ECN recovery for SYN-flood defense.

use crate::wire::ip::IpAddrBytes;

/// Standard Linux/RFC 4987 8-entry MSS quantization table (3 bits).
pub const SYN_COOKIE_MSS_TABLE: [u16; 8] = [536, 1220, 1300, 1400, 1440, 1452, 1460, 8960];

/// Decoded parameters reconstructed from a valid stateless SYN cookie ACK.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DecodedSynCookie {
    pub mss: u16,
    pub snd_wscale: Option<u8>,
    pub sack_permitted: bool,
    pub ts_enabled: bool,
}

/// Stateless keyed SYN cookie generator & validator.
#[derive(Copy, Clone, Debug)]
pub struct SynCookieSecret {
    k0: u64,
    k1: u64,
}

impl Default for SynCookieSecret {
    fn default() -> Self {
        Self::new(0x7276_6973_6f72_5359, 0x4e43_4f4f_4b49_4521)
    }
}

impl SynCookieSecret {
    pub const fn new(k0: u64, k1: u64) -> Self {
        Self { k0, k1 }
    }

    /// Quantize a peer MSS down to the largest table entry `<= mss`.
    #[inline]
    pub fn quantize_mss(mss: u16) -> (u8, u16) {
        let mut idx = 0u8;
        for (i, &entry) in SYN_COOKIE_MSS_TABLE.iter().enumerate() {
            if entry <= mss {
                idx = i as u8;
            }
        }
        (idx, SYN_COOKIE_MSS_TABLE[idx as usize])
    }

    /// Generate a 32-bit SYN-ACK ISN carrying a stateless SYN cookie, plus optional
    /// timestamp `tsval` encoding peer WScale/SACK/TS options in its low 6 bits.
    #[allow(clippy::too_many_arguments)]
    pub fn generate(
        &self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        client_isn: u32,
        peer_mss: u16,
        peer_wscale: Option<u8>,
        peer_sack_perm: bool,
        peer_ts_enabled: bool,
        now_us: u64,
    ) -> (u32, u32) {
        // 64-second time bucket (5 bits: 0..31).
        let t = ((now_us / 64_000_000) & 0x1f) as u32;
        let (mss_idx, _) = Self::quantize_mss(peer_mss);
        let h1 = self.hash_tuple(local_ip, local_port, remote_ip, remote_port, 0);
        let h2 = self.hash_tuple(
            local_ip,
            local_port,
            remote_ip,
            remote_port,
            ((t as u64) << 32) | (client_isn as u64),
        );
        // Layout: top 5 bits = t, next 3 bits = mss_idx, low 24 bits = MAC(h2)
        // XOR-masked with h1 + client_isn so it looks uniformly random on the wire.
        let top8 = ((t << 3) | (mss_idx as u32 & 0x07)) << 24;
        let low24 = (h2 as u32) & 0x00ff_ffff;
        let raw = top8 | low24;
        let cookie = raw.wrapping_add(client_isn).wrapping_add(h1 as u32);

        // Encode WScale (4 bits: 0..14, 15 = disabled) + SACK (1 bit) + ECN/TS marker (1 bit)
        // into the low 6 bits of the server's initial TSval (matching Linux tcp_cookie_init_timestamp).
        let ws_bits: u32 = match peer_wscale {
            Some(ws) => (ws.min(14)) as u32,
            None => 15,
        };
        let sack_bit: u32 = if peer_sack_perm { 1 << 4 } else { 0 };
        let ts_bit: u32 = if peer_ts_enabled { 1 << 5 } else { 0 };
        let now_ms = (now_us / 1_000) as u32;
        let mut tsval = (now_ms & !0x3f) | ts_bit | sack_bit | ws_bits;
        // Never ahead of the clock the connection's later TSvals are made from.
        if tsval > now_ms {
            tsval = tsval.wrapping_sub(0x40);
        }
        (cookie, tsval)
    }

    /// Verify a bare ACK's `(ack_num - 1)` against the current and previous 64-second buckets.
    #[allow(clippy::too_many_arguments)]
    pub fn verify(
        &self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        ack_seq: u32,
        ack_num: u32,
        tsecr: Option<u32>,
        now_us: u64,
    ) -> Option<DecodedSynCookie> {
        let client_isn = ack_seq.wrapping_sub(1);
        let cookie = ack_num.wrapping_sub(1);
        let h1 = self.hash_tuple(local_ip, local_port, remote_ip, remote_port, 0);
        let raw = cookie.wrapping_sub(client_isn).wrapping_sub(h1 as u32);
        let t_cookie = (raw >> 27) & 0x1f;
        let mss_idx = ((raw >> 24) & 0x07) as usize;
        let low24 = raw & 0x00ff_ffff;

        let t_now = ((now_us / 64_000_000) & 0x1f) as u32;
        let age = t_now.wrapping_sub(t_cookie) & 0x1f;
        // Accept current bucket or 1 previous bucket (<= 128s old).
        if age > 1 {
            return None;
        }

        let h2 = self.hash_tuple(
            local_ip,
            local_port,
            remote_ip,
            remote_port,
            ((t_cookie as u64) << 32) | (client_isn as u64),
        );
        if ((h2 as u32) & 0x00ff_ffff) != low24 {
            return None;
        }

        let (snd_wscale, sack_permitted, ts_enabled) = if let Some(ecr) = tsecr {
            let ws_raw = (ecr & 0x0f) as u8;
            let ws = if ws_raw <= 14 { Some(ws_raw) } else { None };
            let sack = (ecr & (1 << 4)) != 0;
            let ts = (ecr & (1 << 5)) != 0;
            (ws, sack, ts)
        } else {
            (None, false, false)
        };

        Some(DecodedSynCookie {
            mss: SYN_COOKIE_MSS_TABLE[mss_idx],
            snd_wscale,
            sack_permitted,
            ts_enabled,
        })
    }

    fn hash_tuple(
        &self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        extra: u64,
    ) -> u64 {
        let mut h = self.k0 ^ extra.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let l0 = u64::from_le_bytes(local_ip.bytes[0..8].try_into().unwrap());
        let l1 = u64::from_le_bytes(local_ip.bytes[8..16].try_into().unwrap());
        let r0 = u64::from_le_bytes(remote_ip.bytes[0..8].try_into().unwrap());
        let r1 = u64::from_le_bytes(remote_ip.bytes[8..16].try_into().unwrap());
        let ports =
            ((local_port as u64) << 16) | (remote_port as u64) | ((local_ip.version as u64) << 32);
        for word in [l0, l1, r0, r1, ports, self.k1] {
            h ^= word;
            h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            h ^= h >> 27;
            h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
            h ^= h >> 31;
        }
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syn_cookie_roundtrip_and_tamper_rejection() {
        let secret = SynCookieSecret::default();
        let lip = IpAddrBytes::v4(10, 0, 0, 1);
        let rip = IpAddrBytes::v4(10, 0, 0, 2);
        let (cookie, tsval) = secret.generate(
            &lip,
            80,
            &rip,
            40000,
            0x1234_5678,
            1460,
            Some(7),
            true,
            true,
            128_000_000,
        );

        let decoded = secret
            .verify(
                &lip,
                80,
                &rip,
                40000,
                0x1234_5679,
                cookie.wrapping_add(1),
                Some(tsval),
                130_000_000,
            )
            .expect("valid cookie");
        assert_eq!(decoded.mss, 1460);
        assert_eq!(decoded.snd_wscale, Some(7));
        assert!(decoded.sack_permitted);
        assert!(decoded.ts_enabled);

        // Tampered ack_num rejected.
        assert!(
            secret
                .verify(
                    &lip,
                    80,
                    &rip,
                    40000,
                    0x1234_5679,
                    cookie.wrapping_add(2),
                    Some(tsval),
                    130_000_000,
                )
                .is_none()
        );

        // Expired bucket (> 128s later) rejected.
        assert!(
            secret
                .verify(
                    &lip,
                    80,
                    &rip,
                    40000,
                    0x1234_5679,
                    cookie.wrapping_add(1),
                    Some(tsval),
                    320_000_000,
                )
                .is_none()
        );
    }
}
