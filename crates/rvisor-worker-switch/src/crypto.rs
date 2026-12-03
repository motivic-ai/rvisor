//! Cryptographic primitives (`#![forbid(unsafe_code)]`) for inter-region tunnel
//! encryption, intra-region tunnel authentication, and HMAC-authenticated switch
//! policy state tokens.
//!
//! Standards:
//! - FIPS 180-4 SHA-256 (pure Rust)
//! - RFC 2104 HMAC-SHA256 (`ring::hmac`)
//! - RFC 8439 ChaCha20, Poly1305, and ChaCha20-Poly1305 AEAD (pure Rust)

/// Size of a SHA-256 / HMAC-SHA256 digest in bytes.
pub const SHA256_LEN: usize = 32;

/// Size of a ChaCha20-Poly1305 key in bytes.
pub const AEAD_KEY_LEN: usize = 32;

/// Size of a ChaCha20-Poly1305 nonce in bytes.
pub const AEAD_NONCE_LEN: usize = 12;

/// Size of a ChaCha20-Poly1305 authentication tag in bytes.
pub const AEAD_TAG_LEN: usize = 16;

/// Error returned when authenticated decryption or MAC verification fails.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CryptoError {
    /// Authentication tag mismatch (tampered or wrong key/nonce/AAD).
    AuthenticationFailed,
    /// Ciphertext buffer was too short to contain an authentication tag.
    CiphertextTooShort,
}

impl core::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::AuthenticationFailed => write!(f, "cryptographic authentication failed"),
            Self::CiphertextTooShort => write!(f, "ciphertext shorter than authentication tag"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// Constant-time equality comparison for equal-length byte slices.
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

// ============================================================================
// FIPS 180-4 SHA-256
// ============================================================================

const SHA256_H0: [u32; 8] = [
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

/// Streaming FIPS 180-4 SHA-256 hasher.
#[derive(Clone, Debug)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// Create a fresh SHA-256 hasher.
    pub const fn new() -> Self {
        Self {
            state: SHA256_H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    /// Absorb `data` into the hasher state.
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
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    /// Finalize and return the 32-byte SHA-256 digest.
    pub fn finalize(mut self) -> [u8; SHA256_LEN] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf = [0u8; 64];
        } else {
            self.buf[self.buf_len..56].fill(0);
        }

        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut out = [0u8; SHA256_LEN];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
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

/// One-shot FIPS 180-4 SHA-256 hash.
pub fn sha256(data: &[u8]) -> [u8; SHA256_LEN] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

// ============================================================================
// RFC 2104 HMAC-SHA256
// ============================================================================

/// Compute RFC 2104 HMAC-SHA256 over `data` using `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; SHA256_LEN] {
    hmac_sha256_parts(key, &[data])
}

/// Compute RFC 2104 HMAC-SHA256 over multiple concatenated message slices.
///
/// Backed by `ring::hmac` (SHA-NI / ARMv8 SHA2 when the CPU has them); see
/// `benches/tunnel_mac_bench.rs` and `BENCHMARKS.md` for why.
pub fn hmac_sha256_parts(key: &[u8], parts: &[&[u8]]) -> [u8; SHA256_LEN] {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let mut ctx = ring::hmac::Context::with_key(&key);
    for part in parts {
        ctx.update(part);
    }
    ctx.sign().as_ref().try_into().unwrap()
}

/// Verify an HMAC-SHA256 tag in constant time.
pub fn verify_hmac_sha256(key: &[u8], data: &[u8], tag: &[u8; SHA256_LEN]) -> bool {
    let expected = hmac_sha256(key, data);
    ct_eq(&expected, tag)
}

/// Verify an HMAC-SHA256 tag over multiple message slices in constant time.
pub fn verify_hmac_sha256_parts(key: &[u8], parts: &[&[u8]], tag: &[u8; SHA256_LEN]) -> bool {
    let expected = hmac_sha256_parts(key, parts);
    ct_eq(&expected, tag)
}

/// Derive a domain-separated 32-byte subkey using HMAC-SHA256.
pub fn derive_subkey(master_key: &[u8; 32], domain_label: &[u8]) -> [u8; 32] {
    hmac_sha256(master_key, domain_label)
}

/// Domain label for the same-region tunnel MAC key.
pub const INTRA_REGION_MAC_LABEL: &[u8] = b"rvisor intra-region tunnel mac";

/// Derive the HMAC-SHA256 key for authenticating same-region tunnel frames.
pub fn intra_region_mac_key(tunnel_key: &[u8; 32]) -> [u8; 32] {
    derive_subkey(tunnel_key, INTRA_REGION_MAC_LABEL)
}

// ============================================================================
// RFC 8439 ChaCha20
// ============================================================================

const CHACHA20_CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

#[inline(always)]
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

/// Generate a single 64-byte RFC 8439 ChaCha20 keystream block.
pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut initial = [0u32; 16];
    initial[0..4].copy_from_slice(&CHACHA20_CONSTANTS);
    for i in 0..8 {
        initial[4 + i] =
            u32::from_le_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
    }
    initial[12] = counter;
    for i in 0..3 {
        initial[13 + i] = u32::from_le_bytes([
            nonce[i * 4],
            nonce[i * 4 + 1],
            nonce[i * 4 + 2],
            nonce[i * 4 + 3],
        ]);
    }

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
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

/// XOR `buf` in-place with the RFC 8439 ChaCha20 keystream starting at `initial_counter`.
pub fn chacha20_xor_in_place(
    key: &[u8; 32],
    initial_counter: u32,
    nonce: &[u8; 12],
    buf: &mut [u8],
) {
    let mut counter = initial_counter;
    let mut offset = 0usize;
    while offset < buf.len() {
        let block = chacha20_block(key, counter, nonce);
        let take = (buf.len() - offset).min(64);
        for i in 0..take {
            buf[offset + i] ^= block[i];
        }
        offset += take;
        counter = counter.wrapping_add(1);
    }
}

// ============================================================================
// RFC 8439 Poly1305 (26-bit limb constant-time arithmetic)
// ============================================================================

/// Streaming RFC 8439 Poly1305 authenticator.
struct Poly1305 {
    r: [u64; 5],
    s: [u64; 5],
    pad: u128,
    h: [u64; 5],
    buf: [u8; 16],
    buf_len: usize,
}

impl Poly1305 {
    fn new(key: &[u8; 32]) -> Self {
        let r0 = (u32::from_le_bytes([key[0], key[1], key[2], key[3]]) & 0x03ff_ffff) as u64;
        let r1 = ((u32::from_le_bytes([key[3], key[4], key[5], key[6]]) >> 2) & 0x03ff_ff03) as u64;
        let r2 = ((u32::from_le_bytes([key[6], key[7], key[8], key[9]]) >> 4) & 0x03ff_c0ff) as u64;
        let r3 =
            ((u32::from_le_bytes([key[9], key[10], key[11], key[12]]) >> 6) & 0x03f0_3fff) as u64;
        let r4 =
            ((u32::from_le_bytes([key[12], key[13], key[14], key[15]]) >> 8) & 0x000f_ffff) as u64;

        let pad = u128::from_le_bytes([
            key[16], key[17], key[18], key[19], key[20], key[21], key[22], key[23], key[24],
            key[25], key[26], key[27], key[28], key[29], key[30], key[31],
        ]);

        Self {
            r: [r0, r1, r2, r3, r4],
            s: [0, r1 * 5, r2 * 5, r3 * 5, r4 * 5],
            pad,
            h: [0; 5],
            buf: [0; 16],
            buf_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let take = (16 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 16 {
                let block = self.buf;
                self.process_block(&block, 1 << 24);
                self.buf_len = 0;
            }
        }

        while data.len() >= 16 {
            let mut block = [0u8; 16];
            block.copy_from_slice(&data[..16]);
            self.process_block(&block, 1 << 24);
            data = &data[16..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn update_zero_pad_to_16(&mut self, len: usize) {
        let rem = len % 16;
        if rem != 0 {
            let zeros = [0u8; 16];
            self.update(&zeros[..16 - rem]);
        }
    }

    #[inline]
    fn process_block(&mut self, block: &[u8; 16], hibit: u64) {
        let mut h0 = self.h[0]
            + (u32::from_le_bytes([block[0], block[1], block[2], block[3]]) & 0x03ff_ffff) as u64;
        let mut h1 = self.h[1]
            + ((u32::from_le_bytes([block[3], block[4], block[5], block[6]]) >> 2) & 0x03ff_ffff)
                as u64;
        let mut h2 = self.h[2]
            + ((u32::from_le_bytes([block[6], block[7], block[8], block[9]]) >> 4) & 0x03ff_ffff)
                as u64;
        let mut h3 = self.h[3]
            + ((u32::from_le_bytes([block[9], block[10], block[11], block[12]]) >> 6) & 0x03ff_ffff)
                as u64;
        let mut h4 = self.h[4]
            + ((u32::from_le_bytes([block[12], block[13], block[14], block[15]]) >> 8) as u64)
            + hibit;

        let [r0, r1, r2, r3, r4] = self.r;
        let [_, s1, s2, s3, s4] = self.s;

        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let mut d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let mut d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let mut d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let mut d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut c = d0 >> 26;
        h0 = d0 & 0x03ff_ffff;
        d1 += c;
        c = d1 >> 26;
        h1 = d1 & 0x03ff_ffff;
        d2 += c;
        c = d2 >> 26;
        h2 = d2 & 0x03ff_ffff;
        d3 += c;
        c = d3 >> 26;
        h3 = d3 & 0x03ff_ffff;
        d4 += c;
        c = d4 >> 26;
        h4 = d4 & 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;

        self.h = [h0, h1, h2, h3, h4];
    }

    fn finalize(mut self) -> [u8; AEAD_TAG_LEN] {
        if self.buf_len > 0 {
            let mut block = [0u8; 16];
            block[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
            block[self.buf_len] = 1;
            self.process_block(&block, 0);
        }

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

        // Select g if h >= 2^130 - 5, else h (constant-time)
        let mask = (g4 >> 63).wrapping_sub(1);
        let inv_mask = !mask;
        h0 = (h0 & inv_mask) | (g0 & mask);
        h1 = (h1 & inv_mask) | (g1 & mask);
        h2 = (h2 & inv_mask) | (g2 & mask);
        h3 = (h3 & inv_mask) | (g3 & mask);
        h4 = (h4 & inv_mask) | (g4 & mask);

        // Combine limbs into 128-bit integer mod 2^128 and add pad.
        let acc = (h0 as u128)
            | ((h1 as u128) << 26)
            | ((h2 as u128) << 52)
            | ((h3 as u128) << 78)
            | ((h4 as u128) << 104);
        acc.wrapping_add(self.pad).to_le_bytes()
    }
}

/// Compute a one-shot RFC 8439 Poly1305 MAC over `msg` with a 32-byte one-time `key`.
pub fn poly1305_mac(key: &[u8; 32], msg: &[u8]) -> [u8; AEAD_TAG_LEN] {
    let mut poly = Poly1305::new(key);
    poly.update(msg);
    poly.finalize()
}

// ============================================================================
// RFC 8439 ChaCha20-Poly1305 AEAD
// ============================================================================

fn compute_aead_tag(
    key: &[u8; AEAD_KEY_LEN],
    nonce: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    ciphertext: &[u8],
) -> [u8; AEAD_TAG_LEN] {
    let otk_block = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&otk_block[..32]);

    let mut poly = Poly1305::new(&otk);
    poly.update(aad);
    poly.update_zero_pad_to_16(aad.len());
    poly.update(ciphertext);
    poly.update_zero_pad_to_16(ciphertext.len());
    poly.update(&(aad.len() as u64).to_le_bytes());
    poly.update(&(ciphertext.len() as u64).to_le_bytes());
    poly.finalize()
}

/// Seal `plaintext` in-place with RFC 8439 ChaCha20-Poly1305 and return the 16-byte tag.
pub fn aead_seal_in_place(
    key: &[u8; AEAD_KEY_LEN],
    nonce: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
) -> [u8; AEAD_TAG_LEN] {
    chacha20_xor_in_place(key, 1, nonce, buf);
    compute_aead_tag(key, nonce, aad, buf)
}

/// Encrypt `plaintext` with RFC 8439 ChaCha20-Poly1305, returning `(ciphertext, tag)`.
pub fn aead_seal(
    key: &[u8; AEAD_KEY_LEN],
    nonce: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; AEAD_TAG_LEN]) {
    let mut ct = plaintext.to_vec();
    let tag = aead_seal_in_place(key, nonce, aad, &mut ct);
    (ct, tag)
}

/// Verify tag and decrypt `buf` in-place with RFC 8439 ChaCha20-Poly1305.
///
/// On tag mismatch, `buf` is left untouched (un-decrypted) and
/// [`CryptoError::AuthenticationFailed`] is returned.
pub fn aead_open_in_place(
    key: &[u8; AEAD_KEY_LEN],
    nonce: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; AEAD_TAG_LEN],
) -> Result<(), CryptoError> {
    let expected = compute_aead_tag(key, nonce, aad, buf);
    if !ct_eq(&expected, tag) {
        return Err(CryptoError::AuthenticationFailed);
    }
    chacha20_xor_in_place(key, 1, nonce, buf);
    Ok(())
}

/// Verify tag and decrypt `ciphertext` with RFC 8439 ChaCha20-Poly1305.
pub fn aead_open(
    key: &[u8; AEAD_KEY_LEN],
    nonce: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; AEAD_TAG_LEN],
) -> Result<Vec<u8>, CryptoError> {
    let mut pt = ciphertext.to_vec();
    aead_open_in_place(key, nonce, aad, &mut pt, tag)?;
    Ok(pt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intra_region_mac_key_fixed_vector() {
        let tunnel_key = std::array::from_fn(|i| i as u8);
        assert_eq!(
            intra_region_mac_key(&tunnel_key),
            [
                0xbe, 0x8c, 0x3c, 0xbf, 0x86, 0x30, 0x33, 0xdb, 0x51, 0x64, 0x9b, 0x1f, 0xc8, 0x91,
                0xa1, 0x36, 0x4b, 0x13, 0x57, 0x52, 0x27, 0x81, 0xd5, 0xf1, 0x67, 0xfb, 0x63, 0xf1,
                0x9f, 0x45, 0xac, 0xfb
            ]
        );
    }

    fn hex_decode(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(clean.len() % 2, 0);
        (0..clean.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn fips_180_4_sha256_vectors() {
        assert_eq!(
            sha256(b"").as_slice(),
            hex_decode("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
                .as_slice()
        );
        assert_eq!(
            sha256(b"abc").as_slice(),
            hex_decode("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
                .as_slice()
        );
        assert_eq!(
            sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").as_slice(),
            hex_decode("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1")
                .as_slice()
        );
    }

    #[test]
    fn rfc_4231_hmac_sha256_vectors() {
        // Test Case 1
        let key1 = [0x0bu8; 20];
        let mac1 = hmac_sha256(&key1, b"Hi There");
        assert_eq!(
            mac1.as_slice(),
            hex_decode("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7")
                .as_slice()
        );

        // Test Case 2
        let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac2.as_slice(),
            hex_decode("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
                .as_slice()
        );

        // Test Case 6 (key longer than block size: 131 bytes of 0xaa)
        let key6 = [0xaau8; 131];
        let mac6 = hmac_sha256(
            &key6,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            mac6.as_slice(),
            hex_decode("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54")
                .as_slice()
        );
    }

    #[test]
    fn rfc_8439_poly1305_and_aead_vectors() {
        // RFC 8439 Section 2.5.2 Poly1305 vector
        let otk: [u8; 32] =
            hex_decode("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b")
                .try_into()
                .unwrap();
        let tag = poly1305_mac(&otk, b"Cryptographic Forum Research Group");
        assert_eq!(
            tag.as_slice(),
            hex_decode("a8061dc1305136c6c22b8baf0c0127a9").as_slice()
        );

        // RFC 8439 Section 2.8.2 AEAD vector
        let key: [u8; 32] =
            hex_decode("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
                .try_into()
                .unwrap();
        let nonce: [u8; 12] = hex_decode("070000004041424344454647").try_into().unwrap();
        let aad = hex_decode("50515253c0c1c2c3c4c5c6c7");
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected_ct = hex_decode(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6\
             3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36\
             92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc\
             3ff4def08e4b7a9de576d26586cec64b6116",
        );
        let expected_tag = hex_decode("1ae10b594f09e26a7e902ecbd0600691");

        let (ct, tag) = aead_seal(&key, &nonce, &aad, plaintext);
        assert_eq!(ct, expected_ct);
        assert_eq!(tag.as_slice(), expected_tag.as_slice());

        let opened = aead_open(&key, &nonce, &aad, &ct, &tag).unwrap();
        assert_eq!(opened, plaintext);

        // Tamper detection
        let mut bad_ct = ct.clone();
        bad_ct[0] ^= 0x01;
        assert_eq!(
            aead_open(&key, &nonce, &aad, &bad_ct, &tag),
            Err(CryptoError::AuthenticationFailed)
        );
    }
}
