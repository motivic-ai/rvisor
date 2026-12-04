//! Hardware-accelerated CRC32C checksums, fast keyed hashing, clocks, and CSPRNG token generation.

use std::collections::hash_map::RandomState;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub use rvisor_common::clock::{Clock, ManualClock};
pub use rvisor_common::crc32c::crc32c;

/// Update an existing CRC32C checksum with `data`.
#[inline]
pub fn crc32c_update(initial: u32, data: &[u8]) -> u32 {
    rvisor_common::crc32c::crc32c_append(initial, data)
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

/// Real wall-clock implementation backed by [`rvisor_common::clock::SystemClock`], with an
/// optional offset for testing.
#[derive(Debug, Default)]
pub struct SystemClock {
    inner: rvisor_common::clock::SystemClock,
    offset_ms: AtomicI64,
}

impl SystemClock {
    pub const fn new() -> Self {
        Self {
            inner: rvisor_common::clock::SystemClock,
            offset_ms: AtomicI64::new(0),
        }
    }

    pub fn advance_ms(&self, delta_ms: i64) {
        self.offset_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> u64 {
        let base = self.inner.now_unix_ms();
        let offset = i128::from(self.offset_ms.load(Ordering::Relaxed));
        let adjusted = i128::from(base).saturating_add(offset);
        if adjusted <= 0 {
            0
        } else {
            u64::try_from(adjusted).unwrap_or(u64::MAX)
        }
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
#[path = "util_test.rs"]
mod tests;
