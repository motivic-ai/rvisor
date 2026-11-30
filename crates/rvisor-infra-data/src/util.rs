//! Zero-dependency CRC32C checksums, fast keyed hashing, clocks, and CSPRNG token generation.

use std::collections::hash_map::RandomState;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Pure-Rust slice-by-16 CRC32C (Castagnoli, polynomial `0x82F6_3B78`) lookup tables (16 KiB,
/// L1d-resident on modern x86_64/arm64 CPUs).
const CRC32C_TABLES: [[u32; 256]; 16] = {
    let mut tables = [[0u32; 256]; 16];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            if c & 1 != 0 {
                c = 0x82F6_3B78 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            k += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut t = 1usize;
    while t < 16 {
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

/// Compute CRC32C (Castagnoli) over `data`.
#[inline]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

#[cfg(not(feature = "crc-bench"))]
pub use crc32c_slice16 as crc32c_update;

#[cfg(feature = "crc-bench")]
static CRC32C_CRATE: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| match std::env::var("RVISOR_DATA_CRC32C").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("slice-by-16") => false,
        Ok("crc32c-crate") => true,
        other => panic!("RVISOR_DATA_CRC32C must be slice-by-16 or crc32c-crate, got {other:?}"),
    });

/// The implementation `crc32c_update` uses with the `crc-bench` feature, read once from
/// `RVISOR_DATA_CRC32C` on first use: `slice-by-16` (the default) or `crc32c-crate`.
#[cfg(feature = "crc-bench")]
pub fn crc32c_impl() -> &'static str {
    if *CRC32C_CRATE {
        "crc32c-crate"
    } else {
        "slice-by-16"
    }
}

/// Update an existing CRC32C checksum with `data` through the implementation [`crc32c_impl`]
/// names.
#[cfg(feature = "crc-bench")]
#[inline]
pub fn crc32c_update(initial: u32, data: &[u8]) -> u32 {
    if *CRC32C_CRATE {
        crc32c::crc32c_append(initial, data)
    } else {
        crc32c_slice16(initial, data)
    }
}

/// Update an existing CRC32C checksum with `data` using pure-Rust slice-by-16 lookup tables.
#[inline]
pub fn crc32c_slice16(initial: u32, data: &[u8]) -> u32 {
    let mut crc = !initial;
    let (chunks16, tail) = data.as_chunks::<16>();
    for &c in chunks16 {
        let w0 = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        let w1 = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        let w2 = u32::from_le_bytes([c[8], c[9], c[10], c[11]]);
        let w3 = u32::from_le_bytes([c[12], c[13], c[14], c[15]]);
        crc = CRC32C_TABLES[15][(w0 & 0xFF) as usize]
            ^ CRC32C_TABLES[14][((w0 >> 8) & 0xFF) as usize]
            ^ CRC32C_TABLES[13][((w0 >> 16) & 0xFF) as usize]
            ^ CRC32C_TABLES[12][((w0 >> 24) & 0xFF) as usize]
            ^ CRC32C_TABLES[11][(w1 & 0xFF) as usize]
            ^ CRC32C_TABLES[10][((w1 >> 8) & 0xFF) as usize]
            ^ CRC32C_TABLES[9][((w1 >> 16) & 0xFF) as usize]
            ^ CRC32C_TABLES[8][((w1 >> 24) & 0xFF) as usize]
            ^ CRC32C_TABLES[7][(w2 & 0xFF) as usize]
            ^ CRC32C_TABLES[6][((w2 >> 8) & 0xFF) as usize]
            ^ CRC32C_TABLES[5][((w2 >> 16) & 0xFF) as usize]
            ^ CRC32C_TABLES[4][((w2 >> 24) & 0xFF) as usize]
            ^ CRC32C_TABLES[3][(w3 & 0xFF) as usize]
            ^ CRC32C_TABLES[2][((w3 >> 8) & 0xFF) as usize]
            ^ CRC32C_TABLES[1][((w3 >> 16) & 0xFF) as usize]
            ^ CRC32C_TABLES[0][((w3 >> 24) & 0xFF) as usize];
    }
    let (chunks8, remainder) = tail.as_chunks::<8>();
    for &c in chunks8 {
        let lo = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = CRC32C_TABLES[7][(lo & 0xFF) as usize]
            ^ CRC32C_TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ CRC32C_TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ CRC32C_TABLES[4][((lo >> 24) & 0xFF) as usize]
            ^ CRC32C_TABLES[3][(hi & 0xFF) as usize]
            ^ CRC32C_TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ CRC32C_TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ CRC32C_TABLES[0][((hi >> 24) & 0xFF) as usize];
    }
    for &b in remainder {
        crc = (crc >> 8) ^ CRC32C_TABLES[0][((crc ^ u32::from(b)) & 0xFF) as usize];
    }
    !crc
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
    fn crc32c_slice_by_16_matches_castagnoli_vector_and_reference() {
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
    fn crc32c_slice16_passes_rfc3720_known_answers() {
        for (data, want) in rfc3720_known_answers() {
            assert_eq!(crc32c_slice16(0, &data), want, "{data:?}");
        }
    }

    #[cfg(feature = "crc-bench")]
    #[test]
    fn crc32c_crate_passes_known_answers_and_matches_slice16_on_random_inputs() {
        for (data, want) in rfc3720_known_answers() {
            assert_eq!(crc32c::crc32c_append(0, &data), want, "{data:?}");
        }
        let mut state = 0x0DDB_1A5E_5BAD_5EEDu64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..2000 {
            let len = (next() % 9000) as usize;
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let initial = next() as u32;
            assert_eq!(
                crc32c::crc32c_append(initial, &data),
                crc32c_slice16(initial, &data),
                "len {len}"
            );
        }
    }
}
