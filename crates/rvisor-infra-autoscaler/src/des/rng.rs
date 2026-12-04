//! Deterministic PRNG (`SplitMix64`) and state-digest hasher for DES backtesting.

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Deterministic 64-bit SplitMix64 PRNG (zero OS/wall-clock entropy).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Construct a new PRNG seeded with `seed`.
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generate the next deterministic `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Generate a uniform integer in `[min_inclusive, max_inclusive]`.
    pub fn next_range_u64(&mut self, min_inclusive: u64, max_inclusive: u64) -> u64 {
        if min_inclusive >= max_inclusive {
            return min_inclusive;
        }
        let span = max_inclusive - min_inclusive;
        if span == u64::MAX {
            return self.next_u64();
        }
        min_inclusive + (self.next_u64() % (span + 1))
    }

    /// Generate a uniform basis-points value in `0..10_000`.
    pub fn next_bps(&mut self) -> u32 {
        (self.next_u64() % 10_000) as u32
    }

    /// Generate a uniform `f64` in `[0.0, 1.0)`.
    pub fn next_f64_unit(&mut self) -> f64 {
        // Use top 53 bits for exact IEEE-754 mantissa precision.
        let bits = self.next_u64() >> 11;
        (bits as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

/// Deterministic decision-stream hasher (FNV-1a mixed with SplitMix64 avalanche).
#[derive(Clone, Debug)]
pub(crate) struct StateHasher {
    hash: u64,
}

impl StateHasher {
    pub(crate) const fn new(seed: u64) -> Self {
        Self {
            hash: FNV1A_OFFSET_BASIS ^ seed,
        }
    }

    pub(crate) fn write_u64(&mut self, value: u64) {
        for byte in value.to_le_bytes() {
            self.hash ^= u64::from(byte);
            self.hash = self.hash.wrapping_mul(FNV1A_PRIME);
        }
    }

    pub(crate) fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        for &byte in s.as_bytes() {
            self.hash ^= u64::from(byte);
            self.hash = self.hash.wrapping_mul(FNV1A_PRIME);
        }
    }

    pub(crate) fn finish(&self) -> u64 {
        let mut z = self.hash.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}
