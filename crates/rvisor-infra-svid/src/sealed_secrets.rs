//! Option B AEAD-sealed spawn secrets bundle carried on `rvisor_protocol::SpawnItem`.
//!
//! Uses `ChaCha20-Poly1305` via `ring::aead` with AAD cryptographically bound to
//! `(job_id, tenant_id, attempt, epoch)` so a sealed blob cannot be replayed onto
//! another job, tenant, attempt, or placement epoch.
//!
//! Plaintext secrets are never persisted in `JobCreateRequest` or `ColdBootOptions`;
//! they travel exclusively inside this ephemeral AEAD ciphertext on `SpawnItem` and
//! are zeroized on drop.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use rvisor_common::hex;
use rvisor_protocol::{Attempt, JobId, MAX_SEALED_SECRETS_BYTES, PlacementEpoch, ProjectId};

/// Current wire version byte for sealed spawn secrets blobs.
pub const SEALED_SECRETS_VERSION: u8 = 1;

/// Symmetric sealing key length in bytes (256-bit `ChaCha20-Poly1305`).
pub const SEALED_SECRETS_KEY_LEN: usize = 32;

/// Scope bit permitting placeholder substitution in HTTP request headers.
pub const SEALED_SCOPE_HEADERS: u8 = 0x01;

/// Scope bit permitting placeholder substitution in bounded HTTP request bodies.
pub const SEALED_SCOPE_BODY: u8 = 0x02;

/// Mask of all defined [`SealedEgressSecret::scope`] bits.
pub const SEALED_SCOPE_KNOWN_MASK: u8 = SEALED_SCOPE_HEADERS | SEALED_SCOPE_BODY;

/// Maximum number of direct environment secrets permitted in one bundle.
pub const MAX_SEALED_ENV_SECRETS: usize = 256;

/// Maximum number of proxy-injected egress secrets permitted in one bundle.
pub const MAX_SEALED_EGRESS_SECRETS: usize = 256;

/// Maximum number of `allow_hosts` patterns per [`SealedEgressSecret`].
pub const MAX_SEALED_ALLOW_HOSTS: usize = 64;

/// Maximum size of a `--secrets-seal-key-file` on disk (1 KiB).
const MAX_SEAL_KEY_FILE_BYTES: usize = 1024;

/// Domain separator prefixed to the AEAD associated data.
const SEALED_SECRETS_AAD_DOMAIN: &[u8] = b"rvisor-spawn-secrets-v1\0";

/// Fixed AAD length: domain(24) + job_id(10) + tenant_id(8) + attempt(4) + epoch(8) = 54 bytes.
const AAD_WIRE_LEN: usize = 24 + 10 + 8 + 4 + 8;

/// Minimum ciphertext length: version(1) + nonce(12) + Poly1305 tag(16).
const MIN_CIPHERTEXT_LEN: usize = 1 + NONCE_LEN + 16;

/// Overwrite a `String`'s heap buffer with zero bytes without `unsafe`.
fn zeroize_string(s: &mut String) {
    let mut bytes = std::mem::take(s).into_bytes();
    bytes.fill(0);
    std::hint::black_box(&bytes);
}

/// Overwrite a byte vector with zero bytes without `unsafe`.
fn zeroize_bytes(buf: &mut Vec<u8>) {
    buf.fill(0);
    std::hint::black_box(buf.as_slice());
    buf.clear();
}

/// Associated data binding a sealed spawn secrets bundle to one exact placement.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SpawnSecretsAad {
    pub job_id: JobId,
    pub tenant_id: ProjectId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
}

impl SpawnSecretsAad {
    /// Encode the canonical domain-separated AAD bytes.
    pub fn to_bytes(&self) -> [u8; AAD_WIRE_LEN] {
        let mut out = [0u8; AAD_WIRE_LEN];
        out[0..24].copy_from_slice(SEALED_SECRETS_AAD_DOMAIN);
        out[24..34].copy_from_slice(&self.job_id.to_le_bytes());
        out[34..42].copy_from_slice(&self.tenant_id.to_le_bytes());
        out[42..46].copy_from_slice(&self.attempt.0.to_le_bytes());
        out[46..54].copy_from_slice(&self.epoch.0.to_le_bytes());
        out
    }
}

/// One proxy-injected egress secret inside a [`SpawnSecretsBundle`].
///
/// [`fmt::Debug`] always redacts [`Self::value`], and [`Drop`] zeroizes it.
#[derive(Clone, Eq, PartialEq)]
pub struct SealedEgressSecret {
    pub env_name: String,
    pub value: String,
    pub allow_hosts: Vec<String>,
    /// Bitmask of [`SEALED_SCOPE_HEADERS`] and [`SEALED_SCOPE_BODY`].
    pub scope: u8,
}

impl fmt::Debug for SealedEgressSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedEgressSecret")
            .field("env_name", &self.env_name)
            .field(
                "value",
                &format_args!("<REDACTED {} bytes>", self.value.len()),
            )
            .field("allow_hosts", &self.allow_hosts)
            .field("scope", &self.scope)
            .finish()
    }
}

impl Drop for SealedEgressSecret {
    fn drop(&mut self) {
        zeroize_string(&mut self.value);
    }
}

/// Option B spawn secrets bundle carried inside `SpawnItem::sealed_secrets`.
///
/// [`fmt::Debug`] always redacts all secret values, and [`Drop`] zeroizes them.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct SpawnSecretsBundle {
    /// Direct environment variable secrets (`(env_name, value)`), injected without
    /// touching the switch MITM egress proxy.
    pub env_secrets: Vec<(String, String)>,
    /// Proxy-injected egress secrets registered with the switch-hosted MITM proxy.
    pub egress_secrets: Vec<SealedEgressSecret>,
}

impl SpawnSecretsBundle {
    /// Return `true` when the bundle carries neither direct env nor egress secrets.
    pub fn is_empty(&self) -> bool {
        self.env_secrets.is_empty() && self.egress_secrets.is_empty()
    }

    /// Return `true` when at least one proxy-injected egress secret is present.
    pub fn has_egress_secrets(&self) -> bool {
        !self.egress_secrets.is_empty()
    }
}

impl fmt::Debug for SpawnSecretsBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env_keys: Vec<&str> = self.env_secrets.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("SpawnSecretsBundle")
            .field("env_secret_names", &env_keys)
            .field("env_secret_values", &"<REDACTED>")
            .field("egress_secrets", &self.egress_secrets)
            .finish()
    }
}

impl Drop for SpawnSecretsBundle {
    fn drop(&mut self) {
        for (_, val) in &mut self.env_secrets {
            zeroize_string(val);
        }
    }
}

/// Errors returned by [`seal_spawn_secrets`], [`unseal_spawn_secrets`], and key-file helpers.
///
/// Error messages never include secret values, key material, or raw ciphertext.
#[derive(Debug)]
pub enum SealedSecretsError {
    /// Bundle failed structural or field validation.
    InvalidBundle(String),
    /// Encoded sealed blob exceeded [`MAX_SEALED_SECRETS_BYTES`].
    TooLarge { actual: usize, max: usize },
    /// Ciphertext carried an unsupported format version byte.
    UnsupportedVersion(u8),
    /// Ciphertext was truncated, malformed, or failed AEAD authentication.
    AuthenticationFailed(&'static str),
    /// Underlying CSPRNG or AEAD primitive failure.
    Crypto(&'static str),
    /// Invalid sealing key format or length.
    InvalidKey(String),
    /// I/O error reading a sealing key file.
    Io(io::Error),
}

impl fmt::Display for SealedSecretsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBundle(msg) => write!(f, "invalid spawn secrets bundle: {msg}"),
            Self::TooLarge { actual, max } => {
                write!(
                    f,
                    "sealed spawn secrets length {actual} exceeds maximum {max} bytes"
                )
            }
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported sealed spawn secrets version: {v}")
            }
            Self::AuthenticationFailed(msg) => {
                write!(f, "sealed spawn secrets authentication failed: {msg}")
            }
            Self::Crypto(msg) => write!(f, "sealed spawn secrets crypto error: {msg}"),
            Self::InvalidKey(msg) => write!(f, "invalid secrets seal key: {msg}"),
            Self::Io(err) => write!(f, "secrets seal key io error: {err}"),
        }
    }
}

impl std::error::Error for SealedSecretsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for SealedSecretsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Seal `bundle` using `ChaCha20-Poly1305` under `key` with AAD bound to `aad`.
///
/// Wire layout: `[version: 1B = 1] [nonce: 12B] [ciphertext || Poly1305 tag: 16B]`.
/// Enforces [`MAX_SEALED_SECRETS_BYTES`] on the resulting sealed blob.
pub fn seal_spawn_secrets(
    key: &[u8; SEALED_SECRETS_KEY_LEN],
    aad: &SpawnSecretsAad,
    bundle: &SpawnSecretsBundle,
) -> Result<Vec<u8>, SealedSecretsError> {
    let mut plaintext = encode_bundle(bundle)?;
    let sealed_len = 1 + NONCE_LEN + plaintext.len() + CHACHA20_POLY1305.tag_len();
    if sealed_len > MAX_SEALED_SECRETS_BYTES {
        zeroize_bytes(&mut plaintext);
        return Err(SealedSecretsError::TooLarge {
            actual: sealed_len,
            max: MAX_SEALED_SECRETS_BYTES,
        });
    }

    let rng = SystemRandom::new();
    let mut nonce_bytes = [0u8; NONCE_LEN];
    if rng.fill(&mut nonce_bytes).is_err() {
        zeroize_bytes(&mut plaintext);
        return Err(SealedSecretsError::Crypto("system CSPRNG failure"));
    }

    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key)
        .map_err(|_| SealedSecretsError::Crypto("failed to initialize ChaCha20-Poly1305 key"))?;
    let aead_key = LessSafeKey::new(unbound);
    let aad_bytes = aad.to_bytes();

    if aead_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(&aad_bytes),
            &mut plaintext,
        )
        .is_err()
    {
        zeroize_bytes(&mut plaintext);
        return Err(SealedSecretsError::Crypto("AEAD seal failed"));
    }

    let mut out = Vec::with_capacity(1 + NONCE_LEN + plaintext.len());
    out.push(SEALED_SECRETS_VERSION);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&plaintext);
    Ok(out)
}

/// Unseal and authenticate a `ChaCha20-Poly1305` sealed spawn secrets blob under `key` and `aad`.
///
/// Fails closed if the blob is truncated, oversized, has an unknown version, has a
/// tampered ciphertext/nonce/tag, or was sealed for a different `(job_id, tenant_id, attempt, epoch)`.
pub fn unseal_spawn_secrets(
    key: &[u8; SEALED_SECRETS_KEY_LEN],
    aad: &SpawnSecretsAad,
    ciphertext: &[u8],
) -> Result<SpawnSecretsBundle, SealedSecretsError> {
    if ciphertext.len() > MAX_SEALED_SECRETS_BYTES {
        return Err(SealedSecretsError::TooLarge {
            actual: ciphertext.len(),
            max: MAX_SEALED_SECRETS_BYTES,
        });
    }
    if ciphertext.len() < MIN_CIPHERTEXT_LEN {
        return Err(SealedSecretsError::AuthenticationFailed(
            "sealed blob shorter than minimum AEAD envelope",
        ));
    }
    let version = ciphertext[0];
    if version != SEALED_SECRETS_VERSION {
        return Err(SealedSecretsError::UnsupportedVersion(version));
    }

    let nonce_bytes: [u8; NONCE_LEN] = ciphertext[1..1 + NONCE_LEN]
        .try_into()
        .map_err(|_| SealedSecretsError::AuthenticationFailed("invalid nonce slice"))?;
    let mut in_out = ciphertext[1 + NONCE_LEN..].to_vec();

    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key)
        .map_err(|_| SealedSecretsError::Crypto("failed to initialize ChaCha20-Poly1305 key"))?;
    let aead_key = LessSafeKey::new(unbound);
    let aad_bytes = aad.to_bytes();

    let res = match aead_key.open_in_place(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(&aad_bytes),
        &mut in_out,
    ) {
        Ok(plaintext) => decode_bundle(plaintext),
        Err(_) => Err(SealedSecretsError::AuthenticationFailed(
            "AEAD tag verification failed (tampered ciphertext, wrong key, or mismatched AAD)",
        )),
    };
    zeroize_bytes(&mut in_out);
    res
}

/// Parse a 32-byte sealing key encoded as 64 hexadecimal characters (optional trailing newline).
///
/// Error messages never echo key material.
pub fn parse_secrets_seal_key(
    raw: &str,
) -> Result<[u8; SEALED_SECRETS_KEY_LEN], SealedSecretsError> {
    let trimmed = raw
        .strip_suffix('\n')
        .unwrap_or(raw)
        .strip_suffix('\r')
        .unwrap_or(raw.strip_suffix('\n').unwrap_or(raw));
    hex::decode_array::<SEALED_SECRETS_KEY_LEN>(trimmed).map_err(|_| {
        SealedSecretsError::InvalidKey(
            "expected exactly 64 hexadecimal characters (32 bytes)".to_owned(),
        )
    })
}

/// Read a 32-byte hex-encoded sealing key from a regular file on disk.
///
/// Error messages name the path, never the file contents.
pub fn read_secrets_seal_key_file(
    path: &Path,
) -> Result<[u8; SEALED_SECRETS_KEY_LEN], SealedSecretsError> {
    let file = File::open(path).map_err(|err| {
        SealedSecretsError::Io(io::Error::new(
            err.kind(),
            format!(
                "cannot read --secrets-seal-key-file `{}`: {err}",
                path.display()
            ),
        ))
    })?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(SealedSecretsError::InvalidKey(format!(
            "`{}` must be a regular file",
            path.display()
        )));
    }
    let mut raw = Vec::new();
    file.take((MAX_SEAL_KEY_FILE_BYTES + 1) as u64)
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_SEAL_KEY_FILE_BYTES {
        zeroize_bytes(&mut raw);
        return Err(SealedSecretsError::InvalidKey(format!(
            "`{}` exceeds {MAX_SEAL_KEY_FILE_BYTES} bytes",
            path.display()
        )));
    }
    let mut text = match String::from_utf8(raw) {
        Ok(s) => s,
        Err(err) => {
            let mut bytes = err.into_bytes();
            zeroize_bytes(&mut bytes);
            return Err(SealedSecretsError::InvalidKey(format!(
                "`{}` is not valid UTF-8",
                path.display()
            )));
        }
    };
    let parsed = parse_secrets_seal_key(&text);
    zeroize_string(&mut text);
    parsed
}

fn encode_bundle(bundle: &SpawnSecretsBundle) -> Result<Vec<u8>, SealedSecretsError> {
    if bundle.env_secrets.len() > MAX_SEALED_ENV_SECRETS {
        return Err(SealedSecretsError::InvalidBundle(format!(
            "env_secrets count {} exceeds maximum {MAX_SEALED_ENV_SECRETS}",
            bundle.env_secrets.len()
        )));
    }
    if bundle.egress_secrets.len() > MAX_SEALED_EGRESS_SECRETS {
        return Err(SealedSecretsError::InvalidBundle(format!(
            "egress_secrets count {} exceeds maximum {MAX_SEALED_EGRESS_SECRETS}",
            bundle.egress_secrets.len()
        )));
    }

    let mut out = Vec::new();
    out.extend_from_slice(&(bundle.env_secrets.len() as u16).to_le_bytes());
    for (name, value) in &bundle.env_secrets {
        if name.is_empty() {
            return Err(SealedSecretsError::InvalidBundle(
                "env secret name must not be empty".to_owned(),
            ));
        }
        put_str_u16(&mut out, name, "env_secret.name")?;
        put_str_u32(&mut out, value, "env_secret.value")?;
    }

    out.extend_from_slice(&(bundle.egress_secrets.len() as u16).to_le_bytes());
    for secret in &bundle.egress_secrets {
        if secret.env_name.is_empty() {
            return Err(SealedSecretsError::InvalidBundle(
                "egress secret env_name must not be empty".to_owned(),
            ));
        }
        if secret.value.is_empty() {
            return Err(SealedSecretsError::InvalidBundle(format!(
                "egress secret `{}` value must not be empty",
                secret.env_name
            )));
        }
        if secret.allow_hosts.is_empty() {
            return Err(SealedSecretsError::InvalidBundle(format!(
                "egress secret `{}` must specify at least one allow_hosts entry",
                secret.env_name
            )));
        }
        if secret.allow_hosts.len() > MAX_SEALED_ALLOW_HOSTS {
            return Err(SealedSecretsError::InvalidBundle(format!(
                "egress secret `{}` allow_hosts count {} exceeds maximum {MAX_SEALED_ALLOW_HOSTS}",
                secret.env_name,
                secret.allow_hosts.len()
            )));
        }
        if (secret.scope & !SEALED_SCOPE_KNOWN_MASK) != 0 {
            return Err(SealedSecretsError::InvalidBundle(format!(
                "egress secret `{}` has unknown scope bits: {:#x}",
                secret.env_name, secret.scope
            )));
        }
        put_str_u16(&mut out, &secret.env_name, "egress_secret.env_name")?;
        put_str_u32(&mut out, &secret.value, "egress_secret.value")?;
        out.push(secret.scope);
        out.extend_from_slice(&(secret.allow_hosts.len() as u16).to_le_bytes());
        for host in &secret.allow_hosts {
            if host.is_empty() {
                return Err(SealedSecretsError::InvalidBundle(format!(
                    "egress secret `{}` has empty allow_hosts entry",
                    secret.env_name
                )));
            }
            put_str_u16(&mut out, host, "egress_secret.allow_host")?;
        }
    }

    Ok(out)
}

fn decode_bundle(bytes: &[u8]) -> Result<SpawnSecretsBundle, SealedSecretsError> {
    let mut cur = PlainCursor::new(bytes);

    let env_count = usize::from(cur.get_u16()?);
    if env_count > MAX_SEALED_ENV_SECRETS {
        return Err(SealedSecretsError::InvalidBundle(format!(
            "env_secrets count {env_count} exceeds maximum {MAX_SEALED_ENV_SECRETS}"
        )));
    }
    let mut env_secrets = Vec::with_capacity(env_count);
    for _ in 0..env_count {
        let name = cur.get_str_u16("env_secret.name")?;
        if name.is_empty() {
            return Err(SealedSecretsError::InvalidBundle(
                "env secret name must not be empty".to_owned(),
            ));
        }
        let value = cur.get_str_u32("env_secret.value")?;
        env_secrets.push((name, value));
    }

    let egress_count = usize::from(cur.get_u16()?);
    if egress_count > MAX_SEALED_EGRESS_SECRETS {
        return Err(SealedSecretsError::InvalidBundle(format!(
            "egress_secrets count {egress_count} exceeds maximum {MAX_SEALED_EGRESS_SECRETS}"
        )));
    }
    let mut egress_secrets = Vec::with_capacity(egress_count);
    for _ in 0..egress_count {
        let env_name = cur.get_str_u16("egress_secret.env_name")?;
        if env_name.is_empty() {
            return Err(SealedSecretsError::InvalidBundle(
                "egress secret env_name must not be empty".to_owned(),
            ));
        }
        let value = cur.get_str_u32("egress_secret.value")?;
        if value.is_empty() {
            return Err(SealedSecretsError::InvalidBundle(format!(
                "egress secret `{env_name}` value must not be empty"
            )));
        }
        let scope = cur.get_u8()?;
        if (scope & !SEALED_SCOPE_KNOWN_MASK) != 0 {
            return Err(SealedSecretsError::InvalidBundle(format!(
                "egress secret `{env_name}` has unknown scope bits: {scope:#x}"
            )));
        }
        let host_count = usize::from(cur.get_u16()?);
        if host_count == 0 || host_count > MAX_SEALED_ALLOW_HOSTS {
            return Err(SealedSecretsError::InvalidBundle(format!(
                "egress secret `{env_name}` allow_hosts count {host_count} out of range 1..={MAX_SEALED_ALLOW_HOSTS}"
            )));
        }
        let mut allow_hosts = Vec::with_capacity(host_count);
        for _ in 0..host_count {
            let host = cur.get_str_u16("egress_secret.allow_host")?;
            if host.is_empty() {
                return Err(SealedSecretsError::InvalidBundle(format!(
                    "egress secret `{env_name}` has empty allow_hosts entry"
                )));
            }
            allow_hosts.push(host);
        }
        egress_secrets.push(SealedEgressSecret {
            env_name,
            value,
            allow_hosts,
            scope,
        });
    }

    if cur.remaining() != 0 {
        return Err(SealedSecretsError::InvalidBundle(
            "unexpected trailing bytes in decrypted secrets bundle".to_owned(),
        ));
    }

    Ok(SpawnSecretsBundle {
        env_secrets,
        egress_secrets,
    })
}

fn put_str_u16(out: &mut Vec<u8>, s: &str, field: &'static str) -> Result<(), SealedSecretsError> {
    let len = u16::try_from(s.len())
        .map_err(|_| SealedSecretsError::InvalidBundle(format!("{field} exceeds u16 length")))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn put_str_u32(out: &mut Vec<u8>, s: &str, field: &'static str) -> Result<(), SealedSecretsError> {
    let len = u32::try_from(s.len())
        .map_err(|_| SealedSecretsError::InvalidBundle(format!("{field} exceeds u32 length")))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

struct PlainCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> PlainCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn get_slice(&mut self, len: usize) -> Result<&'a [u8], SealedSecretsError> {
        let end = self.pos.checked_add(len).ok_or_else(|| {
            SealedSecretsError::InvalidBundle("decrypted secrets bundle truncated".to_owned())
        })?;
        if end > self.buf.len() {
            return Err(SealedSecretsError::InvalidBundle(
                "decrypted secrets bundle truncated".to_owned(),
            ));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn get_u8(&mut self) -> Result<u8, SealedSecretsError> {
        Ok(self.get_slice(1)?[0])
    }

    fn get_u16(&mut self) -> Result<u16, SealedSecretsError> {
        let bytes: [u8; 2] = self.get_slice(2)?.try_into().unwrap();
        Ok(u16::from_le_bytes(bytes))
    }

    fn get_u32(&mut self) -> Result<u32, SealedSecretsError> {
        let bytes: [u8; 4] = self.get_slice(4)?.try_into().unwrap();
        Ok(u32::from_le_bytes(bytes))
    }

    fn get_str_u16(&mut self, field: &'static str) -> Result<String, SealedSecretsError> {
        let len = usize::from(self.get_u16()?);
        let bytes = self.get_slice(len)?;
        std::str::from_utf8(bytes)
            .map(ToOwned::to_owned)
            .map_err(|_| SealedSecretsError::InvalidBundle(format!("{field} is not valid UTF-8")))
    }

    fn get_str_u32(&mut self, field: &'static str) -> Result<String, SealedSecretsError> {
        let len = self.get_u32()? as usize;
        let bytes = self.get_slice(len)?;
        std::str::from_utf8(bytes)
            .map(ToOwned::to_owned)
            .map_err(|_| SealedSecretsError::InvalidBundle(format!("{field} is not valid UTF-8")))
    }
}

#[cfg(test)]
#[path = "sealed_secrets_test.rs"]
mod tests;
