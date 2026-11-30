//! Hardware-accelerated CRC32C checksums, fast keyed hashing, clocks, and CSPRNG token generation.

use std::collections::hash_map::RandomState;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Compute CRC32C (Castagnoli) over `data`.
#[inline]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c::crc32c(data)
}

/// Update an existing CRC32C checksum with `data`.
#[inline]
pub fn crc32c_update(initial: u32, data: &[u8]) -> u32 {
    crc32c::crc32c_append(initial, data)
}

/// Fast keyed non-cryptographic `BuildHasher` (wyhash-style 128-bit multiply-fold) with zero
/// external dependencies.
#[derive(Clone, Copy, Debug)]
pub struct FastBuildHasher {
    seed0: u64,
    seed1: u64,
}

impl Default for FastBuildHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl FastBuildHasher {
    pub fn new() -> Self {
        let rs0 = RandomState::new();
        let rs1 = RandomState::new();
        let seed0 = rs0.hash_one(0x9E37_79B9_7F4A_7C15u64);
        let seed1 = rs1.hash_one(0xBF58_476D_1CE4_E5B9u64);
        Self { seed0, seed1 }
    }
}

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher {
            state: self.seed0,
            seed1: self.seed1,
        }
    }
}

/// Fast 64-bit multiply-fold hasher for integers and byte slices.
#[derive(Clone, Copy, Debug)]
pub struct FastHasher {
    state: u64,
    seed1: u64,
}

const K1: u64 = 0xA076_1D64_78BD_642F;
const K2: u64 = 0xE703_7ED1_A0B4_28DB;

#[inline]
fn wymix(a: u64, b: u64) -> u64 {
    let r = u128::from(a).wrapping_mul(u128::from(b));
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
            8 => {
                let v = u64::from_le_bytes(bytes.try_into().unwrap());
                self.state = wymix(self.state ^ v ^ K1, (self.seed1 ^ K2) | 1);
            }
            16 => {
                let lo = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
                let hi = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                self.state = wymix(self.state ^ lo ^ K1, self.seed1 ^ hi ^ K2);
            }
            _ => {
                let mut acc = self.state ^ (bytes.len() as u64).wrapping_mul(K2);
                let mix1 = (self.seed1 ^ K1) | 1;
                let mix2 = (self.seed1 ^ K2) | 1;
                let (chunks, rem) = bytes.as_chunks::<8>();
                for &c in chunks {
                    let v = u64::from_le_bytes(c);
                    acc = wymix(acc ^ v, mix1);
                }
                if !rem.is_empty() {
                    let mut tail = [0u8; 8];
                    tail[..rem.len()].copy_from_slice(rem);
                    let v = u64::from_le_bytes(tail);
                    acc = wymix(acc ^ v, mix2);
                }
                self.state = wymix(acc, mix2);
            }
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.state = wymix(self.state ^ i ^ K1, (self.seed1 ^ K2) | 1);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

/// Abstract millisecond clock so lock, session, and queue TTL expiry can be tested deterministically.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Real wall-clock implementation backed by [`SystemTime`], with an optional offset for testing.
#[derive(Debug, Default)]
pub struct SystemClock {
    offset_ms: AtomicI64,
}

impl SystemClock {
    pub const fn new() -> Self {
        Self {
            offset_ms: AtomicI64::new(0),
        }
    }

    pub fn advance_ms(&self, delta_ms: i64) {
        self.offset_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        let base = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let offset = i128::from(self.offset_ms.load(Ordering::Relaxed));
        let adjusted = (base as i128).saturating_add(offset);
        if adjusted <= 0 {
            0
        } else {
            u64::try_from(adjusted).unwrap_or(u64::MAX)
        }
    }
}

/// Manual clock for deterministic unit tests.
#[derive(Debug)]
pub struct ManualClock {
    now: AtomicU64,
}

impl ManualClock {
    pub const fn new(start_ms: u64) -> Self {
        Self {
            now: AtomicU64::new(start_ms),
        }
    }

    pub fn set_ms(&self, ms: u64) {
        self.now.store(ms, Ordering::SeqCst);
    }

    pub fn advance_ms(&self, delta_ms: u64) {
        self.now.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// Generate a non-zero 128-bit capability token using `/dev/urandom` with an OS-seeded
/// `RandomState` + monotonic counter fallback.
pub fn generate_capability_token() -> u128 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut buf = [0u8; 16];
    if let Ok(mut f) = File::open("/dev/urandom")
        && f.read_exact(&mut buf).is_ok()
    {
        let val = u128::from_le_bytes(buf);
        if val != 0 {
            return val;
        }
    }
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let rs0 = RandomState::new();
    let rs1 = RandomState::new();
    let lo = rs0.hash_one((seq, now as u64, std::process::id()));
    let hi = rs1.hash_one((seq.wrapping_mul(K1), (now >> 64) as u64));
    let val = u128::from(lo) | (u128::from(hi) << 64);
    if val == 0 { 1 } else { val }
}

/// Generate a non-zero random 64-bit server identifier.
pub fn generate_server_id() -> u64 {
    let tok = generate_capability_token();
    let id = (tok as u64) ^ ((tok >> 64) as u64);
    if id == 0 { 1 } else { id }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32c_reference(initial: u32, data: &[u8]) -> u32 {
        let mut crc = !initial;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0x82F6_3B78;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    #[test]
    fn crc32c_matches_castagnoli_vector_and_reference() {
        // Standard RFC 3720 / Castagnoli check value for ASCII "123456789".
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);

        // Deterministic PRNG buffers across all tail lengths 0..=64 plus 4 KiB + unaligned chunks.
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut buf = Vec::with_capacity(4109);
        for _ in 0..4109 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            buf.push((state & 0xFF) as u8);
        }

        for len in (0usize..=65).chain([127, 128, 255, 1024, 4096, 4109]) {
            let slice = &buf[..len];
            assert_eq!(
                crc32c(slice),
                crc32c_reference(0, slice),
                "mismatch at length {len}"
            );
        }

        // Incremental multi-chunk update MUST match single-shot CRC32C.
        let mut inc = 0u32;
        let mut off = 0usize;
        for step in [3usize, 11, 8, 17, 64, 513, 1024, 2469] {
            let end = (off + step).min(buf.len());
            inc = crc32c_update(inc, &buf[off..end]);
            off = end;
        }
        assert_eq!(inc, crc32c(&buf));
        assert_eq!(inc, crc32c_reference(0, &buf));
    }

    fn rfc3720_known_answers() -> Vec<(Vec<u8>, u32)> {
        vec![
            (Vec::new(), 0),
            (b"123456789".to_vec(), 0xE306_9283),
            (vec![0; 32], 0x8A91_36AA),
            (vec![0xFF; 32], 0x62A8_AB43),
            ((0..32).collect(), 0x46DD_794E),
            ((0..32).rev().collect(), 0x113F_DB5C),
        ]
    }

    #[test]
    fn crc32c_passes_rfc3720_known_answers() {
        for (data, want) in rfc3720_known_answers() {
            assert_eq!(crc32c(&data), want, "{data:?}");
            assert_eq!(crc32c_update(0, &data), want, "{data:?}");
        }
    }
}
