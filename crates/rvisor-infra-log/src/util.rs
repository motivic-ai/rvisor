//! Zero-dependency CRC-32 checksum and fast keyed hash utilities.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

/// Slice-by-4 IEEE 802.3 CRC-32 lookup tables (polynomial `0xEDB8_8320`).
const CRC32_TABLES: [[u32; 256]; 4] = {
    let mut tables = [[0u32; 256]; 4];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            if c & 1 != 0 {
                c = 0xEDB8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            k += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut t = 1usize;
    while t < 4 {
        let mut j = 0usize;
        while j < 256 {
            let prev = tables[t - 1][j];
            tables[t][j] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            j += 1;
        }
        t += 1;
    }
    tables
};

/// Compute standard IEEE 802.3 CRC-32 over `data`.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// Update an existing IEEE 802.3 CRC-32 checksum with `data`.
pub(crate) fn crc32_update(initial: u32, data: &[u8]) -> u32 {
    let mut crc = !initial;
    let (chunks, remainder) = data.as_chunks::<4>();
    for &chunk in chunks {
        let word = u32::from_le_bytes(chunk) ^ crc;
        crc = CRC32_TABLES[3][(word & 0xFF) as usize]
            ^ CRC32_TABLES[2][((word >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[1][((word >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[0][((word >> 24) & 0xFF) as usize];
    }
    for &b in remainder {
        crc = (crc >> 8) ^ CRC32_TABLES[0][((crc ^ b as u32) & 0xFF) as usize];
    }
    !crc
}

/// Fast per-instance keyed `BuildHasher` tailored to fixed-size keys (`u64`, `[u8; 16]`).
///
/// Uses a random 64-bit seed drawn from `std::collections::hash_map::RandomState` at map
/// construction time, then mixes fixed-width words with 128-bit multiply-fold (wyhash-style).
#[derive(Clone, Copy, Debug)]
pub struct FastBuildHasher {
    seed: u64,
}

impl Default for FastBuildHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl FastBuildHasher {
    /// Construct a new hasher builder seeded from `RandomState`.
    pub fn new() -> Self {
        let rs = RandomState::new();
        let seed = rs.hash_one(0x9E37_79B9_7F4A_7C15u64);
        Self { seed }
    }
}

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher { state: self.seed }
    }
}

/// Fast 64-bit multiply-fold hasher for fixed-width integer and byte-array keys.
#[derive(Clone, Copy, Debug)]
pub struct FastHasher {
    state: u64,
}

const K1: u64 = 0xA076_1D64_78BD_642F;
const K2: u64 = 0xE703_7ED1_A0B4_28DB;

#[inline]
fn wymix(a: u64, b: u64) -> u64 {
    let r = (a as u128).wrapping_mul(b as u128);
    (r as u64) ^ ((r >> 64) as u64)
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.state
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        match bytes.len() {
            16 => {
                let lo = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
                let hi = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                self.state = wymix(self.state ^ lo ^ K1, hi ^ K2);
            }
            8 => {
                let v = u64::from_le_bytes(bytes.try_into().unwrap());
                self.state = wymix(self.state ^ v, K1);
            }
            _ => {
                let mut acc = self.state ^ (bytes.len() as u64).wrapping_mul(K2);
                let (chunks, rem) = bytes.as_chunks::<8>();
                for &c in chunks {
                    let v = u64::from_le_bytes(c);
                    acc = wymix(acc ^ v, K1);
                }
                if !rem.is_empty() {
                    let mut tail = [0u8; 8];
                    tail[..rem.len()].copy_from_slice(rem);
                    let v = u64::from_le_bytes(tail);
                    acc = wymix(acc ^ v, K2);
                }
                self.state = acc;
            }
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.state = wymix(self.state ^ i, K1);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.state = wymix(self.state ^ (i as u64), K1);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.state = wymix(self.state ^ (i as u64), K1);
    }
}

/// Deterministic, cross-process stable 64-bit hash (FNV-1a + finalizer) for shard routing.
pub(crate) fn stable_route_hash(tenant_id: u64, request_id: &[u8; 16]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in tenant_id.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    for &b in request_id {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    // SplitMix64 finalizer for uniform modulo distribution.
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_ieee_test_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
        // Incremental matches one-shot across unaligned chunk boundaries.
        let c1 = crc32_update(0, b"12345");
        let c2 = crc32_update(c1, b"6789");
        assert_eq!(c2, 0xCBF4_3926);
    }
}
