//! Zero-dependency deterministic seeded PRNG (`SplitMix64` seeding + `Xoshiro256StarStar`).
//!
//! Produces identical sequences across architectures and runs for identical `u64` seeds,
//! and supports independent named substreams via [`ChaosRng::fork`].

/// Deterministic seeded PRNG backed by `Xoshiro256**`, seeded via `SplitMix64`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChaosRng {
    seed: u64,
    state: [u64; 4],
}

#[inline]
fn splitmix64_step(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
fn fnv1a_64_with_seed(seed: u64, label: &str) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;
    let mut hash = FNV_OFFSET_BASIS ^ seed;
    for byte in seed.to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash ^= 0xFF;
    hash = hash.wrapping_mul(FNV_PRIME);
    for &byte in label.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    let mut mixer = hash;
    splitmix64_step(&mut mixer)
}

impl ChaosRng {
    /// Construct a new deterministic RNG from `seed`.
    pub fn new(seed: u64) -> Self {
        let mut sm = seed;
        let mut state = [
            splitmix64_step(&mut sm),
            splitmix64_step(&mut sm),
            splitmix64_step(&mut sm),
            splitmix64_step(&mut sm),
        ];
        if state == [0; 4] {
            state[0] = 1;
        }
        Self { seed, state }
    }

    /// Return the root seed used to construct this RNG.
    #[inline]
    pub const fn seed(&self) -> u64 {
        self.seed
    }

    /// Generate the next 64-bit pseudorandom value (`Xoshiro256**`).
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let result = self.state[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.state[1] << 17;

        self.state[2] ^= self.state[0];
        self.state[3] ^= self.state[1];
        self.state[1] ^= self.state[2];
        self.state[0] ^= self.state[3];

        self.state[2] ^= t;
        self.state[3] = self.state[3].rotate_left(45);

        result
    }

    /// Uniformly sample an integer in `0..upper` using rejection sampling to avoid modulo bias.
    ///
    /// Returns `0` when `upper <= 1`.
    pub fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        let bound = upper as u64;
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let r = self.next_u64();
            if r >= threshold {
                return (r % bound) as usize;
            }
        }
    }

    /// Uniformly sample a signed integer in the inclusive range `lo..=hi`.
    ///
    /// Returns `lo` when `lo >= hi`.
    pub fn gen_i64_range(&mut self, lo: i64, hi: i64) -> i64 {
        if lo >= hi {
            return lo;
        }
        let span = hi.abs_diff(lo);
        if span == u64::MAX {
            return self.next_u64() as i64;
        }
        let bound = span + 1;
        let threshold = bound.wrapping_neg() % bound;
        let offset = loop {
            let r = self.next_u64();
            if r >= threshold {
                break r % bound;
            }
        };
        lo.wrapping_add_unsigned(offset)
    }

    /// Return `true` with probability `numerator / denominator`.
    ///
    /// Returns `false` when `numerator == 0` or `denominator == 0`, and `true` when
    /// `numerator >= denominator`.
    pub fn chance(&mut self, numerator: u32, denominator: u32) -> bool {
        if numerator == 0 || denominator == 0 {
            return false;
        }
        if numerator >= denominator {
            return true;
        }
        let bound = u64::from(denominator);
        let threshold = bound.wrapping_neg() % bound;
        let sample = loop {
            let r = self.next_u64();
            if r >= threshold {
                break r % bound;
            }
        };
        sample < u64::from(numerator)
    }

    /// Deterministically shuffle `slice` in place using Fisher-Yates.
    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        if slice.len() <= 1 {
            return;
        }
        for i in (1..slice.len()).rev() {
            let j = self.gen_range(i + 1);
            slice.swap(i, j);
        }
    }

    /// Derive an independent deterministic child RNG from `(self.seed, label)`.
    ///
    /// Does not advance the parent RNG's state so subsystems forked in any order get stable,
    /// isolated streams for a given root seed.
    pub fn fork(&self, label: &str) -> Self {
        let derived_seed = fnv1a_64_with_seed(self.seed, label);
        Self::new(derived_seed)
    }
}
