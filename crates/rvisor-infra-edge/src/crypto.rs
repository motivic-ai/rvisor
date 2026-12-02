//! Pure-Rust RFC 8439 ChaCha20-Poly1305 AEAD and FIPS 180-4 SHA-256, plus RFC 2104
//! HMAC-SHA256 backed by `ring::hmac`.
//!
//! Used for L10 cross-region hairpin tunnel confidentiality/integrity, intra-region
//! `RVTN` authentication, and T7c control-stream session authentication. Zero `unsafe`
//! code in this crate.

use core::fmt;
use ring::hkdf;

/// Cryptographic verification or input error.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CryptoError {
    /// Authentication tag did not match (tampered header, payload, nonce, or wrong key).
    AuthenticationFailed,
    /// Input buffer was shorter than required.
    BufferTooShort,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AuthenticationFailed => write!(f, "cryptographic authentication failed"),
            Self::BufferTooShort => write!(f, "cryptographic input buffer too short"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// Constant-time equality comparison for fixed-size or equal-length byte slices.
#[inline]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// SHA-256 (FIPS 180-4) & HMAC-SHA256 (RFC 2104 / RFC 4231)
// ---------------------------------------------------------------------------

const SHA256_IV: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Incremental SHA-256 hasher.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    /// Create a fresh SHA-256 hasher.
    pub const fn new() -> Self {
        Self {
            state: SHA256_IV,
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    /// Feed bytes into the hash state.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }

        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    /// Finalize and return the 32-byte digest.
    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    #[inline]
    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

/// One-shot SHA-256 digest.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

/// Compute HMAC-SHA256(key, data) per RFC 2104.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    hmac_sha256_parts(key, &[data])
}

/// Compute HMAC-SHA256(key, parts[0] || parts[1] || ...) per RFC 2104 without copying.
///
/// Backed by `ring::hmac` (SHA-NI / ARMv8 SHA2 when the CPU has them).
pub fn hmac_sha256_parts(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let mut ctx = ring::hmac::Context::with_key(&key);
    for part in parts {
        ctx.update(part);
    }
    ctx.sign().as_ref().try_into().unwrap()
}

/// Verify an HMAC-SHA256 tag in constant time.
pub fn verify_hmac_sha256(key: &[u8], data: &[u8], expected_tag: &[u8; 32]) -> bool {
    let computed = hmac_sha256(key, data);
    ct_eq(&computed, expected_tag)
}

/// Verify an HMAC-SHA256 tag over multiple message slices in constant time.
pub fn verify_hmac_sha256_parts(key: &[u8], parts: &[&[u8]], expected_tag: &[u8; 32]) -> bool {
    let computed = hmac_sha256_parts(key, parts);
    ct_eq(&computed, expected_tag)
}

// ---------------------------------------------------------------------------
// ChaCha20 (RFC 8439 §2.3 - §2.4)
// ---------------------------------------------------------------------------

const CHACHA20_CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

#[inline]
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(16);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(12);

    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(8);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(7);
}

/// Produce one 64-byte ChaCha20 keystream block for `(key, counter, nonce)`.
pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut initial = [0u32; 16];
    initial[0..4].copy_from_slice(&CHACHA20_CONSTANTS);
    for i in 0..8 {
        initial[4 + i] = u32::from_le_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
    }
    initial[12] = counter;
    initial[13] = u32::from_le_bytes(nonce[0..4].try_into().unwrap());
    initial[14] = u32::from_le_bytes(nonce[4..8].try_into().unwrap());
    initial[15] = u32::from_le_bytes(nonce[8..12].try_into().unwrap());

    let mut working = initial;
    for _ in 0..10 {
        // Column rounds
        quarter_round(&mut working, 0, 4, 8, 12);
        quarter_round(&mut working, 1, 5, 9, 13);
        quarter_round(&mut working, 2, 6, 10, 14);
        quarter_round(&mut working, 3, 7, 11, 15);
        // Diagonal rounds
        quarter_round(&mut working, 0, 5, 10, 15);
        quarter_round(&mut working, 1, 6, 11, 12);
        quarter_round(&mut working, 2, 7, 8, 13);
        quarter_round(&mut working, 3, 4, 9, 14);
    }

    let mut out = [0u8; 64];
    for i in 0..16 {
        let word = working[i].wrapping_add(initial[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

/// XOR `buf` in-place with the ChaCha20 keystream starting at `initial_counter`.
pub fn chacha20_xor_in_place(
    key: &[u8; 32],
    initial_counter: u32,
    nonce: &[u8; 12],
    buf: &mut [u8],
) {
    let mut counter = initial_counter;
    for chunk in buf.chunks_mut(64) {
        let block = chacha20_block(key, counter, nonce);
        for (b, &k) in chunk.iter_mut().zip(block.iter()) {
            *b ^= k;
        }
        counter = counter.wrapping_add(1);
    }
}

// ---------------------------------------------------------------------------
// Poly1305 (RFC 8439 §2.5) — 5 x 26-bit limbs mod (2^130 - 5)
// ---------------------------------------------------------------------------

/// Streaming Poly1305 one-time authenticator.
pub struct Poly1305 {
    r: [u64; 5],
    s_times_5: [u64; 4],
    pad: u128,
    h: [u64; 5],
    buf: [u8; 16],
    buf_len: usize,
}

impl Poly1305 {
    /// Initialize Poly1305 from a 32-byte one-time key `(r || s)`.
    pub fn new(key: &[u8; 32]) -> Self {
        let mut r_bytes = [0u8; 16];
        r_bytes.copy_from_slice(&key[0..16]);
        // RFC 8439 §2.5 clamping
        r_bytes[3] &= 15;
        r_bytes[7] &= 15;
        r_bytes[11] &= 15;
        r_bytes[15] &= 15;
        r_bytes[4] &= 252;
        r_bytes[8] &= 252;
        r_bytes[12] &= 252;

        let r_int = u128::from_le_bytes(r_bytes);
        let r0 = (r_int & 0x03ff_ffff) as u64;
        let r1 = ((r_int >> 26) & 0x03ff_ffff) as u64;
        let r2 = ((r_int >> 52) & 0x03ff_ffff) as u64;
        let r3 = ((r_int >> 78) & 0x03ff_ffff) as u64;
        let r4 = ((r_int >> 104) & 0x03ff_ffff) as u64;

        let pad = u128::from_le_bytes(key[16..32].try_into().unwrap());

        Self {
            r: [r0, r1, r2, r3, r4],
            s_times_5: [r1 * 5, r2 * 5, r3 * 5, r4 * 5],
            pad,
            h: [0u64; 5],
            buf: [0u8; 16],
            buf_len: 0,
        }
    }

    /// Feed data into the authenticator.
    pub fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let take = (16 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 16 {
                let block = self.buf;
                self.process_block(&block, 16);
                self.buf_len = 0;
            }
        }

        while data.len() >= 16 {
            let block: &[u8; 16] = data[..16].try_into().unwrap();
            self.process_block(block, 16);
            data = &data[16..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    /// Pad with zero bytes to the next 16-byte boundary (RFC 8439 §2.8 `pad16`).
    pub fn pad16(&mut self) {
        if self.buf_len > 0 {
            let rem = 16 - self.buf_len;
            const ZEROS: [u8; 16] = [0u8; 16];
            self.update(&ZEROS[..rem]);
        }
    }

    /// Finalize and return the 16-byte Poly1305 authentication tag.
    pub fn finalize(mut self) -> [u8; 16] {
        if self.buf_len > 0 {
            let len = self.buf_len;
            let block = self.buf;
            self.process_block(&block, len);
        }

        // Full carry propagation
        let [mut h0, mut h1, mut h2, mut h3, mut h4] = self.h;
        let mut c = h1 >> 26;
        h1 &= 0x03ff_ffff;
        h2 += c;
        c = h2 >> 26;
        h2 &= 0x03ff_ffff;
        h3 += c;
        c = h3 >> 26;
        h3 &= 0x03ff_ffff;
        h4 += c;
        c = h4 >> 26;
        h4 &= 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;

        // Compute g = h + 5 - 2^130
        let mut g0 = h0 + 5;
        c = g0 >> 26;
        g0 &= 0x03ff_ffff;
        let mut g1 = h1 + c;
        c = g1 >> 26;
        g1 &= 0x03ff_ffff;
        let mut g2 = h2 + c;
        c = g2 >> 26;
        g2 &= 0x03ff_ffff;
        let mut g3 = h3 + c;
        c = g3 >> 26;
        g3 &= 0x03ff_ffff;
        let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

        // If g4 underflowed (bit 63 == 1), h < 2^130 - 5, so keep h; otherwise select g.
        let select_h = (g4 >> 63).wrapping_neg(); // all 1s if h < p, else 0
        let select_g = !select_h;
        h0 = (h0 & select_h) | (g0 & select_g);
        h1 = (h1 & select_h) | (g1 & select_g);
        h2 = (h2 & select_h) | (g2 & select_g);
        h3 = (h3 & select_h) | (g3 & select_g);
        h4 = (h4 & select_h) | (g4 & select_g);

        let h_128 = (h0 as u128)
            | ((h1 as u128) << 26)
            | ((h2 as u128) << 52)
            | ((h3 as u128) << 78)
            | ((h4 as u128) << 104);
        let mac = h_128.wrapping_add(self.pad);
        mac.to_le_bytes()
    }

    #[inline]
    fn process_block(&mut self, block: &[u8; 16], len: usize) {
        let mut padded = [0u8; 17];
        padded[..len].copy_from_slice(&block[..len]);
        padded[len] = 1;

        let lo = u128::from_le_bytes(padded[0..16].try_into().unwrap());
        let hi = padded[16] as u64;

        let h0 = self.h[0] + (lo & 0x03ff_ffff) as u64;
        let h1 = self.h[1] + ((lo >> 26) & 0x03ff_ffff) as u64;
        let h2 = self.h[2] + ((lo >> 52) & 0x03ff_ffff) as u64;
        let h3 = self.h[3] + ((lo >> 78) & 0x03ff_ffff) as u64;
        let h4 = self.h[4] + ((lo >> 104) & 0x03ff_ffff) as u64 + (hi << 24);

        let [r0, r1, r2, r3, r4] = self.r;
        let [s1, s2, s3, s4] = self.s_times_5;

        let d0 = (h0 as u128) * (r0 as u128)
            + (h1 as u128) * (s4 as u128)
            + (h2 as u128) * (s3 as u128)
            + (h3 as u128) * (s2 as u128)
            + (h4 as u128) * (s1 as u128);
        let mut d1 = (h0 as u128) * (r1 as u128)
            + (h1 as u128) * (r0 as u128)
            + (h2 as u128) * (s4 as u128)
            + (h3 as u128) * (s3 as u128)
            + (h4 as u128) * (s2 as u128);
        let mut d2 = (h0 as u128) * (r2 as u128)
            + (h1 as u128) * (r1 as u128)
            + (h2 as u128) * (r0 as u128)
            + (h3 as u128) * (s4 as u128)
            + (h4 as u128) * (s3 as u128);
        let mut d3 = (h0 as u128) * (r3 as u128)
            + (h1 as u128) * (r2 as u128)
            + (h2 as u128) * (r1 as u128)
            + (h3 as u128) * (r0 as u128)
            + (h4 as u128) * (s4 as u128);
        let mut d4 = (h0 as u128) * (r4 as u128)
            + (h1 as u128) * (r3 as u128)
            + (h2 as u128) * (r2 as u128)
            + (h3 as u128) * (r1 as u128)
            + (h4 as u128) * (r0 as u128);

        let c = d0 >> 26;
        let mut nh0 = (d0 & 0x03ff_ffff) as u64;
        d1 += c;
        let c = d1 >> 26;
        let mut nh1 = (d1 & 0x03ff_ffff) as u64;
        d2 += c;
        let c = d2 >> 26;
        let nh2 = (d2 & 0x03ff_ffff) as u64;
        d3 += c;
        let c = d3 >> 26;
        let nh3 = (d3 & 0x03ff_ffff) as u64;
        d4 += c;
        let c = d4 >> 26;
        let nh4 = (d4 & 0x03ff_ffff) as u64;

        nh0 += (c as u64) * 5;
        let c = nh0 >> 26;
        nh0 &= 0x03ff_ffff;
        nh1 += c;

        self.h = [nh0, nh1, nh2, nh3, nh4];
    }
}

/// One-shot Poly1305 MAC computation.
pub fn poly1305_mac(key: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    let mut p = Poly1305::new(key);
    p.update(msg);
    p.finalize()
}

// ---------------------------------------------------------------------------
// AEAD_CHACHA20_POLY1305 (RFC 8439 §2.8)
// ---------------------------------------------------------------------------

fn compute_aead_tag(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let otk_block = chacha20_block(key, 0, nonce);
    let otk: &[u8; 32] = otk_block[0..32].try_into().unwrap();

    let mut poly = Poly1305::new(otk);
    poly.update(aad);
    poly.pad16();
    poly.update(ciphertext);
    poly.pad16();
    poly.update(&(aad.len() as u64).to_le_bytes());
    poly.update(&(ciphertext.len() as u64).to_le_bytes());
    poly.finalize()
}

/// The ChaCha20-Poly1305 key for one edge relay sender and direction.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct RelaySubkey(pub(crate) [u8; 32]);

/// Derive the sender key from the regional key for the source-to-destination direction.
pub fn derive_relay_subkey(
    regional_key: &[u8; 32],
    src_region_id: u16,
    dst_region_id: u16,
    key_id: u16,
    sender: &[u8; 16],
) -> RelaySubkey {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, b"rvisor edge relay v1");
    let prk = salt.extract(regional_key);
    let mut key = [0; 32];
    prk.expand(
        &[
            b"sender subkey",
            &src_region_id.to_le_bytes(),
            &dst_region_id.to_le_bytes(),
            &key_id.to_le_bytes(),
            sender,
        ],
        hkdf::HKDF_SHA256,
    )
    .expect("one HKDF-SHA256 block")
    .fill(&mut key)
    .expect("32-byte subkey");
    RelaySubkey(key)
}

pub(crate) fn verify_aead_tag(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Result<(), CryptoError> {
    if ct_eq(&compute_aead_tag(key, nonce, aad, ciphertext), tag) {
        Ok(())
    } else {
        Err(CryptoError::AuthenticationFailed)
    }
}

/// Encrypt `buf` in-place with RFC 8439 `AEAD_CHACHA20_POLY1305` and return the 16-byte tag.
pub fn aead_seal_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
) -> [u8; 16] {
    chacha20_xor_in_place(key, 1, nonce, buf);
    compute_aead_tag(key, nonce, aad, buf)
}

/// Verify the 16-byte tag and decrypt `buf` in-place with RFC 8439 `AEAD_CHACHA20_POLY1305`.
///
/// Authenticates before decrypting so unauthenticated bytes are never exposed on error.
pub fn aead_open_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; 16],
) -> Result<(), CryptoError> {
    verify_aead_tag(key, nonce, aad, buf, tag)?;
    chacha20_xor_in_place(key, 1, nonce, buf);
    Ok(())
}

/// Sliding anti-replay window (128 packets) for UDP AEAD tunnels (RFC 6479 style).
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct ReplayWindow {
    highest_seq: u64,
    bitmap: u128,
    initialized: bool,
}

impl ReplayWindow {
    /// Create a fresh replay window.
    pub const fn new() -> Self {
        Self {
            highest_seq: 0,
            bitmap: 0,
            initialized: false,
        }
    }

    /// Check whether `seq` is acceptable without advancing state (used before AEAD open).
    pub const fn check(&self, seq: u64) -> bool {
        if !self.initialized {
            return true;
        }
        if seq > self.highest_seq {
            return true;
        }
        let delta = self.highest_seq - seq;
        if delta >= 128 {
            return false;
        }
        (self.bitmap & (1u128 << delta)) == 0
    }

    /// Record `seq` after AEAD verification succeeds. Returns `false` if replayed or too old.
    pub fn accept(&mut self, seq: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            self.bitmap = 1;
            return true;
        }
        if seq > self.highest_seq {
            let shift = seq - self.highest_seq;
            if shift >= 128 {
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.highest_seq = seq;
            true
        } else {
            let delta = self.highest_seq - seq;
            if delta >= 128 {
                return false;
            }
            let mask = 1u128 << delta;
            if (self.bitmap & mask) != 0 {
                return false;
            }
            self.bitmap |= mask;
            true
        }
    }
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let filtered: String = s
            .chars()
            .filter(|c| !c.is_whitespace() && *c != ':')
            .collect();
        assert_eq!(filtered.len() % 2, 0);
        (0..filtered.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&filtered[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn relay_hkdf_rfc5869_case_1() {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, &hex("000102030405060708090a0b0c"));
        let mut out = [0; 32];
        salt.extract(&[0x0b; 22])
            .expand(&[&hex("f0f1f2f3f4f5f6f7f8f9")], hkdf::HKDF_SHA256)
            .unwrap()
            .fill(&mut out)
            .unwrap();
        assert_eq!(
            out.as_slice(),
            hex("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf")
        );
    }

    #[test]
    fn relay_subkey_fixed_vector() {
        let sender = std::array::from_fn(|i| i as u8);
        let prk = hmac_sha256_parts(b"rvisor edge relay v1", &[&[0x42; 32]]);
        let block = hmac_sha256_parts(
            &prk,
            &[
                b"sender subkey",
                &[0x34, 0x12, 0x78, 0x56, 0xbc, 0x9a],
                &sender,
                &[1],
            ],
        );
        assert_eq!(
            block.as_slice(),
            hex("27cb8a46b990a11cf420edad905bdb0e406ee6fc388db274f7dcbd99d6967a70")
        );
        assert_eq!(
            derive_relay_subkey(&[0x42; 32], 0x1234, 0x5678, 0x9abc, &sender).0,
            block
        );
    }

    #[test]
    fn relay_subkey_binds_every_input() {
        let derive = derive_relay_subkey;
        let base = derive(&[1; 32], 2, 3, 4, &[5; 16]);
        for other in [
            derive(&[0; 32], 2, 3, 4, &[5; 16]),
            derive(&[1; 32], 3, 3, 4, &[5; 16]),
            derive(&[1; 32], 2, 2, 4, &[5; 16]),
            derive(&[1; 32], 2, 3, 5, &[5; 16]),
            derive(&[1; 32], 2, 3, 4, &[4; 16]),
        ] {
            assert!(other != base);
        }
    }

    #[test]
    fn sha256_fips_180_4_vectors() {
        assert_eq!(
            sha256(b"").as_slice(),
            hex("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855").as_slice()
        );
        assert_eq!(
            sha256(b"abc").as_slice(),
            hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").as_slice()
        );
        assert_eq!(
            sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").as_slice(),
            hex("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1").as_slice()
        );
    }

    #[test]
    fn hmac_sha256_rfc4231_vectors() {
        // RFC 4231 Test Case 1
        let key1 = [0x0bu8; 20];
        let mac1 = hmac_sha256(&key1, b"Hi There");
        assert_eq!(
            mac1.as_slice(),
            hex("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7").as_slice()
        );

        // RFC 4231 Test Case 2
        let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac2.as_slice(),
            hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843").as_slice()
        );

        // RFC 4231 Test Case 3
        let key3 = [0xaau8; 20];
        let data3 = [0xddu8; 50];
        let mac3 = hmac_sha256(&key3, &data3);
        assert_eq!(
            mac3.as_slice(),
            hex("773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe").as_slice()
        );

        // RFC 4231 Test Case 6 (key longer than block size 64: 131 bytes of 0xaa)
        let key6 = [0xaau8; 131];
        let mac6 = hmac_sha256(
            &key6,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            mac6.as_slice(),
            hex("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54").as_slice()
        );
    }

    #[test]
    fn chacha20_rfc8439_section_2_4_2_vector() {
        let key: [u8; 32] = hex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")
            .try_into()
            .unwrap();
        let nonce: [u8; 12] = hex("000000000000004a00000000").try_into().unwrap();
        let mut buf = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.".to_vec();
        chacha20_xor_in_place(&key, 1, &nonce, &mut buf);
        let expected = hex("6e2e359a2568f98041ba0728dd0d6981\
             e97e7aec1d4360c20a27afccfd9fae0b\
             f91b65c5524733ab8f593dabcd62b357\
             1639d624e65152ab8f530c359f0861d8\
             07ca0dbf500d6a6156a38e088a22b65e\
             52bc514d16ccf806818ce91ab7793736\
             5af90bbf74a35be6b40b8eedf2785e42\
             874d");
        assert_eq!(buf, expected);
    }

    #[test]
    fn poly1305_rfc8439_section_2_5_2_vector() {
        let key: [u8; 32] = hex("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b")
            .try_into()
            .unwrap();
        let msg = b"Cryptographic Forum Research Group";
        let tag = poly1305_mac(&key, msg);
        assert_eq!(
            tag.as_slice(),
            hex("a8061dc1305136c6c22b8baf0c0127a9").as_slice()
        );
    }

    #[test]
    fn aead_chacha20_poly1305_rfc8439_section_2_8_2_vector() {
        let key: [u8; 32] = hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
            .try_into()
            .unwrap();
        let nonce: [u8; 12] = hex("070000004041424344454647").try_into().unwrap();
        let aad = hex("50515253c0c1c2c3c4c5c6c7");
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

        let mut buf = plaintext.to_vec();
        let tag = aead_seal_in_place(&key, &nonce, &aad, &mut buf);

        let expected_ct = hex("d31a8d34648e60db7b86afbc53ef7ec2\
             a4aded51296e08fea9e2b5a736ee62d6\
             3dbea45e8ca9671282fafb69da92728b\
             1a71de0a9e060b2905d6a5b67ecd3b36\
             92ddbd7f2d778b8c9803aee328091b58\
             fab324e4fad675945585808b4831d7bc\
             3ff4def08e4b7a9de576d26586cec64b\
             6116");
        let expected_tag = hex("1ae10b594f09e26a7e902ecbd0600691");
        assert_eq!(buf, expected_ct);
        assert_eq!(tag.as_slice(), expected_tag.as_slice());

        // Valid open recovers plaintext.
        aead_open_in_place(&key, &nonce, &aad, &mut buf, &tag).unwrap();
        assert_eq!(buf.as_slice(), plaintext.as_slice());

        // Tampering with ciphertext, AAD, or tag fails authentication and leaves buf untouched.
        let mut tampered = expected_ct.clone();
        tampered[5] ^= 0x01;
        let orig = tampered.clone();
        assert_eq!(
            aead_open_in_place(&key, &nonce, &aad, &mut tampered, &tag),
            Err(CryptoError::AuthenticationFailed)
        );
        assert_eq!(tampered, orig);

        let mut bad_aad = aad.clone();
        bad_aad[0] ^= 0x80;
        let mut ct_copy = expected_ct.clone();
        assert_eq!(
            aead_open_in_place(&key, &nonce, &bad_aad, &mut ct_copy, &tag),
            Err(CryptoError::AuthenticationFailed)
        );
    }

    #[test]
    fn replay_window_handles_reordering_and_rejects_duplicates() {
        let mut w = ReplayWindow::new();
        assert!(w.accept(10));
        assert!(!w.accept(10)); // duplicate
        assert!(w.accept(5)); // out-of-order within window
        assert!(!w.accept(5)); // duplicate
        assert!(w.accept(200)); // jump forward
        assert!(!w.accept(72)); // 200 - 72 == 128 -> outside window
        assert!(w.accept(73)); // 200 - 73 == 127 -> inside window
        assert!(!w.accept(73));
    }
}
