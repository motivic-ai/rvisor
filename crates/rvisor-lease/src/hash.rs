//! Fast, zero-dependency, `#![forbid(unsafe_code)]` randomized hasher for internal lease maps.
//!
//! Uses a 64-bit Fx-style multiply-xor mix (`K = 0x517cc1b727220a95`) over 8-byte chunks, avoiding
//! SipHash overhead on short resource/holder keys while remaining 100% safe Rust. Each
//! [`FastBuildHasher`] instance is seeded with a non-zero randomized seed derived from
//! [`std::collections::hash_map::RandomState`] to resist HashDoS on untrusted resource/holder keys;
//! all externally visible outputs and snapshots are explicitly sorted for determinism.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

const FX_K: u64 = 0x517c_c1b7_2722_0a95;

#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^= x >> 33;
    x
}

fn process_seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| {
        let s1 = RandomState::new().hash_one(0u64);
        let s2 = RandomState::new().hash_one(1u64);
        let seed = mix64(s1 ^ s2.rotate_left(32) ^ FX_K);
        if seed == 0 { FX_K } else { seed }
    })
}

fn next_instance_seed() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = mix64(process_seed() ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    if seed == 0 { FX_K } else { seed }
}

/// Fast 64-bit Fx-style [`Hasher`] implemented in pure safe Rust.
pub(crate) struct FastHasher {
    hash: u64,
}

impl FastHasher {
    #[inline]
    fn with_seed(seed: u64) -> Self {
        Self { hash: seed }
    }

    #[inline]
    fn add_word(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(FX_K);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        // Final avalanche mix for strong low-bit entropy in power-of-two tables.
        let mut h = self.hash;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.add_word(u64::from_ne_bytes(*chunk));
        }
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            self.add_word(u64::from_ne_bytes(tail));
        }
        // Mix length to distinguish trailing zero bytes.
        self.add_word(bytes.len() as u64);
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_word(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add_word(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_word(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }
}

/// Randomized [`BuildHasher`] constructing [`FastHasher`] instances with a per-instance
/// non-zero seed derived from [`RandomState`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct FastBuildHasher {
    seed: u64,
}

impl FastBuildHasher {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            seed: next_instance_seed(),
        }
    }
}

impl Default for FastBuildHasher {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher::with_seed(self.seed)
    }
}

pub(crate) type FastMap<K, V> = HashMap<K, V, FastBuildHasher>;
pub(crate) type FastSet<T> = HashSet<T, FastBuildHasher>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_hasher_uses_distinct_non_zero_seeds() {
        let h1 = FastBuildHasher::new();
        let h2 = FastBuildHasher::new();
        assert_ne!(h1.seed, 0);
        assert_ne!(h2.seed, 0);
        assert_ne!(h1.seed, h2.seed);

        let h1_clone = h1;
        assert_eq!(
            h1.hash_one("tenant/resource-1"),
            h1_clone.hash_one("tenant/resource-1")
        );
        assert_ne!(
            h1.hash_one("tenant/resource-1"),
            h2.hash_one("tenant/resource-1")
        );
    }
}
