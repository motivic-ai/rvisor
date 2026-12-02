//! Ed25519 signing, verification, and key-file parsing for binary [`DataGrant`] records.
//!
//! `rvisor-infra-api` is the sole issuer ([`DataGrantIssuer`]); `rvisor-warden` and
//! `rvisor-infra-data` verify presented grant bytes against a rotated set of public keys
//! ([`DataGrantVerifier`]) loaded from a `<kid>:<64 hex characters>` key file via
//! [`parse_data_grant_key_file`].

use std::collections::HashMap;
use std::fmt;
use std::sync::RwLock;

use ring::signature::{ED25519, UnparsedPublicKey};
use rvisor_protocol::{
    DATA_GRANT_DOMAIN, DATA_GRANT_SIGNATURE_LEN, DataGrant, MAX_DATA_GRANT_LEN, WireError,
};

use crate::ca::Ed25519KeyMaterial;

/// Errors produced when issuing, verifying, or loading verification keys for a [`DataGrant`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataGrantError {
    /// Encoded grant exceeds [`MAX_DATA_GRANT_LEN`].
    TooLarge,
    /// Binary decoding or grant validation failed.
    Malformed(WireError),
    /// Signing key ID (`kid`) is not present in the verifier's key set.
    UnknownKeyId(u32),
    /// Ed25519 signature verification failed.
    InvalidSignature,
    /// Grant has expired (`now_unix_ms > not_after_unix_ms`).
    Expired,
    /// Verification key file parsing failed at a 1-based line number.
    InvalidKeyFile {
        /// 1-based line number where parsing failed.
        line: usize,
        /// Human-readable reason for the refusal.
        message: String,
    },
    /// Internal signing or key material error.
    Crypto(String),
}

impl fmt::Display for DataGrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "data grant exceeds maximum length"),
            Self::Malformed(err) => write!(f, "malformed data grant: {err}"),
            Self::UnknownKeyId(kid) => write!(f, "unknown data grant key id {kid}"),
            Self::InvalidSignature => write!(f, "data grant signature is invalid"),
            Self::Expired => write!(f, "data grant has expired"),
            Self::InvalidKeyFile { line, message } => {
                write!(f, "invalid data grant key file at line {line}: {message}")
            }
            Self::Crypto(msg) => write!(f, "data grant cryptographic error: {msg}"),
        }
    }
}

impl std::error::Error for DataGrantError {}

/// Public verification key for a data grant signing key, identified by `kid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DataGrantPublicKey {
    /// Key rotation identifier embedded in each issued grant.
    pub kid: u32,
    /// 32-byte raw Ed25519 public key.
    pub public_key: [u8; 32],
}

impl DataGrantPublicKey {
    /// Formats this key as one `<kid>:<64 lower-case hex characters>` key-file line.
    pub fn to_key_file_line(&self) -> String {
        let mut out = format!("{}:", self.kid);
        for b in self.public_key {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
        }
        out
    }
}

/// Ed25519 signing keypair with a rotation key ID (`kid`).
#[derive(Debug, Clone)]
pub struct DataGrantKeyPair {
    kid: u32,
    material: Ed25519KeyMaterial,
}

impl DataGrantKeyPair {
    /// Generates a fresh Ed25519 data grant signing keypair with key ID `kid`.
    pub fn generate(kid: u32) -> Result<Self, DataGrantError> {
        let material =
            Ed25519KeyMaterial::generate().map_err(|e| DataGrantError::Crypto(e.to_string()))?;
        Ok(Self { kid, material })
    }

    /// Loads a data grant signing keypair from PKCS#8 DER bytes.
    pub fn from_pkcs8_der(kid: u32, pkcs8_der: Vec<u8>) -> Result<Self, DataGrantError> {
        let material = Ed25519KeyMaterial::from_pkcs8_der(pkcs8_der)
            .map_err(|e| DataGrantError::Crypto(e.to_string()))?;
        Ok(Self { kid, material })
    }

    /// Returns this key's rotation identifier (`kid`).
    pub fn kid(&self) -> u32 {
        self.kid
    }

    /// Returns the PKCS#8 DER bytes of this signing keypair.
    pub fn pkcs8_der(&self) -> &[u8] {
        self.material.pkcs8_der()
    }

    /// Exports the corresponding [`DataGrantPublicKey`] for distribution to verifiers.
    pub fn public_key(&self) -> DataGrantPublicKey {
        DataGrantPublicKey {
            kid: self.kid,
            public_key: *self.material.public_key(),
        }
    }
}

/// Issues Ed25519-signed binary [`DataGrant`] records with hot-swappable key rotation (`kid`).
pub struct DataGrantIssuer {
    active_key: RwLock<DataGrantKeyPair>,
}

impl DataGrantIssuer {
    /// Creates a new issuer signing with `initial_key`.
    pub fn new(initial_key: DataGrantKeyPair) -> Self {
        Self {
            active_key: RwLock::new(initial_key),
        }
    }

    /// Atomically rotates the active signing key to `next_key`.
    pub fn rotate_key(&self, next_key: DataGrantKeyPair) {
        let mut guard = self
            .active_key
            .write()
            .expect("DataGrantIssuer lock poisoned");
        *guard = next_key;
    }

    /// Returns the public key of the currently active signing key.
    pub fn active_public_key(&self) -> DataGrantPublicKey {
        self.active_key
            .read()
            .expect("DataGrantIssuer lock poisoned")
            .public_key()
    }

    /// Signs `grant` using the active key (setting `kid` to the active key's ID) and returns
    /// the encoded binary grant (`signed_bytes || signature`).
    pub fn issue(&self, grant: &DataGrant) -> Result<Vec<u8>, DataGrantError> {
        let key = self
            .active_key
            .read()
            .expect("DataGrantIssuer lock poisoned")
            .clone();

        let mut to_sign = grant.clone();
        to_sign.kid = key.kid;
        let signed_bytes = to_sign
            .encode_signed_bytes()
            .map_err(DataGrantError::Malformed)?;

        let signing_input = build_signing_input(&signed_bytes);
        let kp = key
            .material
            .key_pair()
            .map_err(|e| DataGrantError::Crypto(e.to_string()))?;
        let sig = kp.sign(&signing_input);

        let mut raw = Vec::with_capacity(signed_bytes.len() + DATA_GRANT_SIGNATURE_LEN);
        raw.extend_from_slice(&signed_bytes);
        raw.extend_from_slice(sig.as_ref());
        Ok(raw)
    }
}

/// Verifies Ed25519-signed binary [`DataGrant`] records against a rotated public-key set.
pub struct DataGrantVerifier {
    keys: RwLock<HashMap<u32, [u8; 32]>>,
}

impl DataGrantVerifier {
    /// Creates a verifier initialized with the given public keys.
    pub fn new(keys: impl IntoIterator<Item = DataGrantPublicKey>) -> Self {
        let mut map = HashMap::new();
        for k in keys {
            map.insert(k.kid, k.public_key);
        }
        Self {
            keys: RwLock::new(map),
        }
    }

    /// Adds or updates a public key (used to introduce a new `kid` before rotating the issuer).
    pub fn add_key(&self, key: DataGrantPublicKey) {
        let mut guard = self.keys.write().expect("DataGrantVerifier lock poisoned");
        guard.insert(key.kid, key.public_key);
    }

    /// Removes a retired key ID (`kid`) after its overlap window ends.
    pub fn remove_key(&self, kid: u32) -> bool {
        let mut guard = self.keys.write().expect("DataGrantVerifier lock poisoned");
        guard.remove(&kid).is_some()
    }

    /// Atomically replaces the entire verification key set.
    pub fn replace_keys(&self, keys: impl IntoIterator<Item = DataGrantPublicKey>) {
        let mut map = HashMap::new();
        for k in keys {
            map.insert(k.kid, k.public_key);
        }
        let mut guard = self.keys.write().expect("DataGrantVerifier lock poisoned");
        *guard = map;
    }

    /// Verifies binary grant `bytes` at `now_unix_ms`.
    ///
    /// Enforces, in order: length bound ([`MAX_DATA_GRANT_LEN`]), strict binary decode,
    /// known `kid`, Ed25519 signature over `DATA_GRANT_DOMAIN || signed_bytes`, and expiry
    /// (`now_unix_ms > not_after_unix_ms` is refused with [`DataGrantError::Expired`], with no
    /// skew allowance).
    pub fn verify(&self, bytes: &[u8], now_unix_ms: u64) -> Result<DataGrant, DataGrantError> {
        if bytes.len() > MAX_DATA_GRANT_LEN {
            return Err(DataGrantError::TooLarge);
        }

        let (grant, signed_bytes, signature) =
            DataGrant::decode(bytes).map_err(DataGrantError::Malformed)?;

        let pubkey = {
            let guard = self.keys.read().expect("DataGrantVerifier lock poisoned");
            guard
                .get(&grant.kid)
                .copied()
                .ok_or(DataGrantError::UnknownKeyId(grant.kid))?
        };

        let signing_input = build_signing_input(signed_bytes);
        UnparsedPublicKey::new(&ED25519, &pubkey)
            .verify(&signing_input, signature)
            .map_err(|_| DataGrantError::InvalidSignature)?;

        if now_unix_ms > grant.not_after_unix_ms {
            return Err(DataGrantError::Expired);
        }

        Ok(grant)
    }
}

/// Parses a data grant verification key file.
///
/// Format: one key per line (`<kid>:<64 hex characters>`), where `<kid>` is an unsigned
/// decimal `u32` and the key is 32 raw Ed25519 public-key bytes encoded as 64 ASCII hex
/// digits. Blank lines and `#` comment lines are ignored. Duplicate `kid`s and malformed lines
/// are refused with [`DataGrantError::InvalidKeyFile`] naming the 1-based line number.
pub fn parse_data_grant_key_file(
    contents: &str,
) -> Result<Vec<DataGrantPublicKey>, DataGrantError> {
    let mut keys = Vec::new();
    let mut seen: HashMap<u32, usize> = HashMap::new();

    for (idx, raw_line) in contents.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((kid_str, hex_str)) = line.split_once(':') else {
            return Err(DataGrantError::InvalidKeyFile {
                line: line_no,
                message: "expected '<kid>:<64 hex characters>'".into(),
            });
        };
        const MAX_KID_DIGITS: usize = 10; // u32::MAX is 4_294_967_295 (10 decimal digits)
        if kid_str.is_empty() {
            return Err(DataGrantError::InvalidKeyFile {
                line: line_no,
                message: "empty key id (0 bytes)".into(),
            });
        }
        if kid_str.len() > MAX_KID_DIGITS {
            return Err(DataGrantError::InvalidKeyFile {
                line: line_no,
                message: format!(
                    "key id too long: {} bytes (max {MAX_KID_DIGITS} decimal digits)",
                    kid_str.len()
                ),
            });
        }
        if !kid_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(DataGrantError::InvalidKeyFile {
                line: line_no,
                message: format!("invalid non-numeric key id ({} bytes)", kid_str.len()),
            });
        }
        let kid: u32 = kid_str
            .parse()
            .map_err(|_| DataGrantError::InvalidKeyFile {
                line: line_no,
                message: format!("key id out of u32 range ({} digits)", kid_str.len()),
            })?;
        let public_key =
            decode_hex_32(hex_str).map_err(|message| DataGrantError::InvalidKeyFile {
                line: line_no,
                message,
            })?;
        if let Some(prev_line) = seen.insert(kid, line_no) {
            return Err(DataGrantError::InvalidKeyFile {
                line: line_no,
                message: format!("duplicate key id {kid} (first defined at line {prev_line})"),
            });
        }
        keys.push(DataGrantPublicKey { kid, public_key });
    }

    Ok(keys)
}

fn build_signing_input(signed_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(DATA_GRANT_DOMAIN.len() + signed_bytes.len());
    out.extend_from_slice(DATA_GRANT_DOMAIN);
    out.extend_from_slice(signed_bytes);
    out
}

fn decode_hex_32(hex: &str) -> Result<[u8; 32], String> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(format!(
            "expected 64 hex characters for Ed25519 public key, got {}",
            bytes.len()
        ));
    }
    let mut out = [0u8; 32];
    for (i, &[hi_b, lo_b]) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble(hi_b)
            .ok_or_else(|| format!("non-hex character at key byte offset {}", i * 2))?;
        let lo = hex_nibble(lo_b)
            .ok_or_else(|| format!("non-hex character at key byte offset {}", i * 2 + 1))?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
