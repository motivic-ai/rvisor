//! Fast, zero-dependency, `#![forbid(unsafe_code)]` deterministic hasher for internal lease maps.
//!
//! Uses a 64-bit Fx-style multiply-xor mix (`K = 0x517cc1b727220a95`) over 8-byte chunks, avoiding
//! SipHash overhead on short resource/holder keys while remaining 100% safe Rust.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};

const FX_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fast 64-bit Fx-style [`Hasher`] implemented in pure safe Rust.
#[derive(Default)]
pub(crate) struct FastHasher {
    hash: u64,
}

impl FastHasher {
    #[inline]
    fn add_word(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(FX_SEED);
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

/// [`BuildHasher`] constructing [`FastHasher`].
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct FastBuildHasher;

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher::default()
    }
}

pub(crate) type FastMap<K, V> = HashMap<K, V, FastBuildHasher>;
