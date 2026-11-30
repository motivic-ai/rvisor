//! Short-lived Ed25519-signed direct interactive attach tickets (`AttachTicket`)
//! issued by `rvisor-infra-api` and verified by `rvisor-worker` and `rvisor-infra-edge`.

use std::collections::HashMap;
use std::fmt;
use std::sync::RwLock;

use ring::signature::{ED25519, UnparsedPublicKey};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};

use crate::ca::Ed25519KeyMaterial;

/// Default attach ticket TTL: 60 seconds (`60_000` ms).
pub const DEFAULT_ATTACH_TICKET_TTL_MS: u64 = 60_000;

/// Maximum permitted encoded ticket length (in bytes/chars), guarding verifiers
/// against unbounded allocations on untrusted headers or query parameters.
pub const MAX_ATTACH_TICKET_LEN: usize = 2048;

/// HTTP header carrying an attach ticket.
pub const ATTACH_TICKET_HEADER: &str = "X-Rvisor-Attach-Ticket";

const TICKET_VERSION: u8 = 1;
const TICKET_DOMAIN: &[u8] = b"rvisor.attach-ticket.v1";
const MAX_TARGET_ADDR_LEN: usize = 512;
const FIXED_HEADER_LEN: usize = 1 + 4 + JobId::WIRE_LEN + 8 + 8 + 1 + 16 + 8 + 8 + 2;
const SIGNATURE_LEN: usize = 64;

/// Errors produced when issuing or verifying an attach ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketError {
    /// Ticket exceeds [`MAX_ATTACH_TICKET_LEN`].
    TooLarge,
    /// Base64url or binary payload decoding failed.
    Malformed(String),
    /// Signing key ID (`kid`) is not present in the verifier's active/grace key set.
    UnknownKeyId(u32),
    /// Ed25519 signature verification failed.
    InvalidSignature,
    /// Ticket has expired (`now_unix_ms > exp_unix_ms`) or has invalid timestamps.
    Expired,
    /// Ticket claims did not match expected job, epoch, target address, or kind.
    ClaimMismatch(String),
    /// Internal signing error.
    Crypto(String),
}

impl fmt::Display for TicketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "attach ticket exceeds maximum length"),
            Self::Malformed(msg) => write!(f, "malformed attach ticket: {msg}"),
            Self::UnknownKeyId(kid) => write!(f, "unknown attach ticket key id {kid}"),
            Self::InvalidSignature => write!(f, "attach ticket signature is invalid"),
            Self::Expired => write!(f, "attach ticket has expired"),
            Self::ClaimMismatch(msg) => write!(f, "attach ticket claim mismatch: {msg}"),
            Self::Crypto(msg) => write!(f, "attach ticket cryptographic error: {msg}"),
        }
    }
}

impl std::error::Error for TicketError {}

/// Interactive attach session kind authorized by an attach ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AttachTicketKind {
    /// Interactive PTY console attach (`rvisor shell`).
    Pty = 1,
    /// Direct exec stream attach.
    Exec = 2,
}

impl AttachTicketKind {
    fn from_byte(b: u8) -> Result<Self, TicketError> {
        match b {
            1 => Ok(Self::Pty),
            2 => Ok(Self::Exec),
            other => Err(TicketError::Malformed(format!(
                "unknown attach ticket kind {other}"
            ))),
        }
    }
}

/// Claims embedded in a signed direct-attach ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachTicketClaims {
    /// Target job identifier.
    pub job_id: JobId,
    /// Owning tenant identifier.
    pub tenant_id: TenantId,
    /// Expected placement epoch fencing stale attachments after move/re-placement.
    pub epoch: PlacementEpoch,
    /// Interactive session kind (`Pty` or `Exec`).
    pub kind: AttachTicketKind,
    /// Unique interactive session identifier.
    pub session_id: u128,
    /// Target worker or edge address bound to this ticket.
    pub target_addr: String,
    /// Ticket issuance timestamp (UTC Unix milliseconds).
    pub issued_at_unix_ms: u64,
    /// Ticket expiration timestamp (UTC Unix milliseconds).
    pub exp_unix_ms: u64,
}

impl AttachTicketClaims {
    /// Convenience constructor setting `exp_unix_ms = issued_at_unix_ms + DEFAULT_ATTACH_TICKET_TTL_MS`.
    pub fn with_default_ttl(
        job_id: JobId,
        tenant_id: TenantId,
        epoch: PlacementEpoch,
        kind: AttachTicketKind,
        session_id: u128,
        target_addr: impl Into<String>,
        issued_at_unix_ms: u64,
    ) -> Self {
        Self {
            job_id,
            tenant_id,
            epoch,
            kind,
            session_id,
            target_addr: target_addr.into(),
            issued_at_unix_ms,
            exp_unix_ms: issued_at_unix_ms.saturating_add(DEFAULT_ATTACH_TICKET_TTL_MS),
        }
    }
}

/// Public verification key for an attach ticket signing key, identified by `kid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachTicketPublicKey {
    /// Key rotation identifier embedded in each issued ticket.
    pub kid: u32,
    /// 32-byte raw Ed25519 public key.
    pub public_key: [u8; 32],
}

/// Ed25519 signing keypair with a rotation key ID (`kid`).
#[derive(Debug, Clone)]
pub struct AttachTicketKeyPair {
    kid: u32,
    material: Ed25519KeyMaterial,
}

impl AttachTicketKeyPair {
    /// Generates a fresh Ed25519 attach ticket signing keypair with key ID `kid`.
    pub fn generate(kid: u32) -> Result<Self, TicketError> {
        let material =
            Ed25519KeyMaterial::generate().map_err(|e| TicketError::Crypto(e.to_string()))?;
        Ok(Self { kid, material })
    }

    /// Loads an attach ticket signing keypair from PKCS#8 DER bytes.
    pub fn from_pkcs8_der(kid: u32, pkcs8_der: Vec<u8>) -> Result<Self, TicketError> {
        let material = Ed25519KeyMaterial::from_pkcs8_der(pkcs8_der)
            .map_err(|e| TicketError::Crypto(e.to_string()))?;
        Ok(Self { kid, material })
    }

    /// Returns this key's rotation identifier (`kid`).
    pub fn kid(&self) -> u32 {
        self.kid
    }

    /// Exports the corresponding [`AttachTicketPublicKey`] for distribution to verifiers.
    pub fn public_key(&self) -> AttachTicketPublicKey {
        AttachTicketPublicKey {
            kid: self.kid,
            public_key: *self.material.public_key(),
        }
    }
}

/// Issues Ed25519-signed attach tickets with hot-swappable key rotation (`kid`).
pub struct AttachTicketIssuer {
    active_key: RwLock<AttachTicketKeyPair>,
}

impl AttachTicketIssuer {
    /// Creates a new issuer signing with `initial_key`.
    pub fn new(initial_key: AttachTicketKeyPair) -> Self {
        Self {
            active_key: RwLock::new(initial_key),
        }
    }

    /// Atomically rotates the active signing key to `next_key`.
    pub fn rotate_key(&self, next_key: AttachTicketKeyPair) {
        let mut guard = self
            .active_key
            .write()
            .expect("AttachTicketIssuer lock poisoned");
        *guard = next_key;
    }

    /// Returns the public key of the currently active signing key.
    pub fn active_public_key(&self) -> AttachTicketPublicKey {
        self.active_key
            .read()
            .expect("AttachTicketIssuer lock poisoned")
            .public_key()
    }

    /// Signs `claims` and encodes the ticket as a compact URL-safe base64url (no padding) string.
    pub fn issue(&self, claims: &AttachTicketClaims) -> Result<String, TicketError> {
        if claims.target_addr.len() > MAX_TARGET_ADDR_LEN {
            return Err(TicketError::Malformed(format!(
                "target_addr exceeds {MAX_TARGET_ADDR_LEN} bytes"
            )));
        }
        if claims.issued_at_unix_ms > claims.exp_unix_ms {
            return Err(TicketError::Expired);
        }

        let key = self
            .active_key
            .read()
            .expect("AttachTicketIssuer lock poisoned")
            .clone();

        let payload = encode_payload(key.kid, claims);
        let signing_input = build_signing_input(&payload);
        let kp = key
            .material
            .key_pair()
            .map_err(|e| TicketError::Crypto(e.to_string()))?;
        let sig = kp.sign(&signing_input);

        let mut raw = Vec::with_capacity(payload.len() + SIGNATURE_LEN);
        raw.extend_from_slice(&payload);
        raw.extend_from_slice(sig.as_ref());

        let encoded = base64url_encode(&raw);
        if encoded.len() > MAX_ATTACH_TICKET_LEN {
            return Err(TicketError::TooLarge);
        }
        Ok(encoded)
    }
}

/// Optional claim expectations enforced during [`AttachTicketVerifier::verify`].
#[derive(Debug, Clone)]
pub struct AttachTicketVerifyOptions {
    /// Current wall-clock time in UTC Unix milliseconds.
    pub now_unix_ms: u64,
    /// If set, requires `claims.job_id == expected_job_id`.
    pub expected_job_id: Option<JobId>,
    /// If set, requires `claims.epoch == expected_epoch`.
    pub expected_epoch: Option<PlacementEpoch>,
    /// If set, requires `claims.target_addr == expected_target_addr`.
    pub expected_target_addr: Option<String>,
    /// If set, requires `claims.kind == expected_kind`.
    pub expected_kind: Option<AttachTicketKind>,
}

impl AttachTicketVerifyOptions {
    /// Creates verification options checking signature and expiration at `now_unix_ms`.
    pub fn at(now_unix_ms: u64) -> Self {
        Self {
            now_unix_ms,
            expected_job_id: None,
            expected_epoch: None,
            expected_target_addr: None,
            expected_kind: None,
        }
    }

    /// Requires the ticket to match `job_id`.
    pub fn with_job_id(mut self, job_id: JobId) -> Self {
        self.expected_job_id = Some(job_id);
        self
    }

    /// Requires the ticket to match `epoch`.
    pub fn with_epoch(mut self, epoch: PlacementEpoch) -> Self {
        self.expected_epoch = Some(epoch);
        self
    }

    /// Requires the ticket to match `target_addr`.
    pub fn with_target_addr(mut self, target_addr: impl Into<String>) -> Self {
        self.expected_target_addr = Some(target_addr.into());
        self
    }

    /// Requires the ticket to match `kind`.
    pub fn with_kind(mut self, kind: AttachTicketKind) -> Self {
        self.expected_kind = Some(kind);
        self
    }
}

/// Verifies Ed25519-signed attach tickets against a set of active and grace-period public keys.
pub struct AttachTicketVerifier {
    keys: RwLock<HashMap<u32, [u8; 32]>>,
}

impl AttachTicketVerifier {
    /// Creates a verifier initialized with the given public keys.
    pub fn new(keys: impl IntoIterator<Item = AttachTicketPublicKey>) -> Self {
        let mut map = HashMap::new();
        for k in keys {
            map.insert(k.kid, k.public_key);
        }
        Self {
            keys: RwLock::new(map),
        }
    }

    /// Adds or updates a public key (used to introduce a new `kid` before rotating the issuer).
    pub fn add_key(&self, key: AttachTicketPublicKey) {
        let mut guard = self
            .keys
            .write()
            .expect("AttachTicketVerifier lock poisoned");
        guard.insert(key.kid, key.public_key);
    }

    /// Removes a retired key ID (`kid`) after its overlap grace window ends.
    pub fn remove_key(&self, kid: u32) -> bool {
        let mut guard = self
            .keys
            .write()
            .expect("AttachTicketVerifier lock poisoned");
        guard.remove(&kid).is_some()
    }

    /// Atomically replaces the entire active/grace key set.
    pub fn replace_keys(&self, keys: impl IntoIterator<Item = AttachTicketPublicKey>) {
        let mut map = HashMap::new();
        for k in keys {
            map.insert(k.kid, k.public_key);
        }
        let mut guard = self
            .keys
            .write()
            .expect("AttachTicketVerifier lock poisoned");
        *guard = map;
    }

    /// Decodes, cryptographically verifies, and validates an encoded attach ticket string.
    pub fn verify(
        &self,
        token: &str,
        opts: &AttachTicketVerifyOptions,
    ) -> Result<AttachTicketClaims, TicketError> {
        if token.is_empty() {
            return Err(TicketError::Malformed("empty attach ticket".into()));
        }
        if token.len() > MAX_ATTACH_TICKET_LEN {
            return Err(TicketError::TooLarge);
        }

        let raw = base64url_decode(token)?;
        if raw.len() < FIXED_HEADER_LEN + SIGNATURE_LEN {
            return Err(TicketError::Malformed("attach ticket truncated".into()));
        }

        let payload_len = raw.len() - SIGNATURE_LEN;
        let payload = &raw[..payload_len];
        let signature = &raw[payload_len..];

        let (kid, claims) = decode_payload(payload)?;

        let pubkey = {
            let guard = self
                .keys
                .read()
                .expect("AttachTicketVerifier lock poisoned");
            guard
                .get(&kid)
                .copied()
                .ok_or(TicketError::UnknownKeyId(kid))?
        };

        let signing_input = build_signing_input(payload);
        UnparsedPublicKey::new(&ED25519, &pubkey)
            .verify(&signing_input, signature)
            .map_err(|_| TicketError::InvalidSignature)?;

        if claims.issued_at_unix_ms > claims.exp_unix_ms || opts.now_unix_ms > claims.exp_unix_ms {
            return Err(TicketError::Expired);
        }

        if let Some(expected_job) = opts.expected_job_id
            && claims.job_id != expected_job
        {
            return Err(TicketError::ClaimMismatch(format!(
                "expected job_id {:?}, got {:?}",
                expected_job, claims.job_id
            )));
        }
        if let Some(expected_epoch) = opts.expected_epoch
            && claims.epoch != expected_epoch
        {
            return Err(TicketError::ClaimMismatch(format!(
                "expected epoch {:?}, got {:?}",
                expected_epoch, claims.epoch
            )));
        }
        if let Some(ref expected_addr) = opts.expected_target_addr
            && &claims.target_addr != expected_addr
        {
            return Err(TicketError::ClaimMismatch(format!(
                "expected target_addr {expected_addr:?}, got {:?}",
                claims.target_addr
            )));
        }
        if let Some(expected_kind) = opts.expected_kind
            && claims.kind != expected_kind
        {
            return Err(TicketError::ClaimMismatch(format!(
                "expected kind {expected_kind:?}, got {:?}",
                claims.kind
            )));
        }

        Ok(claims)
    }
}

fn build_signing_input(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(TICKET_DOMAIN.len() + payload.len());
    out.extend_from_slice(TICKET_DOMAIN);
    out.extend_from_slice(payload);
    out
}

fn encode_payload(kid: u32, claims: &AttachTicketClaims) -> Vec<u8> {
    let mut out = Vec::with_capacity(FIXED_HEADER_LEN + claims.target_addr.len());
    out.push(TICKET_VERSION);
    out.extend_from_slice(&kid.to_le_bytes());
    out.extend_from_slice(&claims.job_id.to_le_bytes());
    out.extend_from_slice(&claims.tenant_id.to_le_bytes());
    out.extend_from_slice(&claims.epoch.0.to_le_bytes());
    out.push(claims.kind as u8);
    out.extend_from_slice(&claims.session_id.to_le_bytes());
    out.extend_from_slice(&claims.issued_at_unix_ms.to_le_bytes());
    out.extend_from_slice(&claims.exp_unix_ms.to_le_bytes());
    out.extend_from_slice(&(claims.target_addr.len() as u16).to_le_bytes());
    out.extend_from_slice(claims.target_addr.as_bytes());
    out
}

fn decode_payload(payload: &[u8]) -> Result<(u32, AttachTicketClaims), TicketError> {
    if payload.len() < FIXED_HEADER_LEN {
        return Err(TicketError::Malformed("payload shorter than header".into()));
    }
    if payload[0] != TICKET_VERSION {
        return Err(TicketError::Malformed(format!(
            "unsupported attach ticket version {}",
            payload[0]
        )));
    }
    let mut off = 1;
    let kid = u32::from_le_bytes(payload[off..off + 4].try_into().expect("len checked"));
    off += 4;
    let job_bytes: [u8; JobId::WIRE_LEN] = payload[off..off + JobId::WIRE_LEN]
        .try_into()
        .expect("len checked");
    let job_id = JobId::from_le_bytes(job_bytes);
    off += JobId::WIRE_LEN;
    let tenant_id = u64::from_le_bytes(payload[off..off + 8].try_into().expect("len checked"));
    off += 8;
    let epoch = PlacementEpoch(u64::from_le_bytes(
        payload[off..off + 8].try_into().expect("len checked"),
    ));
    off += 8;
    let kind = AttachTicketKind::from_byte(payload[off])?;
    off += 1;
    let session_id = u128::from_le_bytes(payload[off..off + 16].try_into().expect("len checked"));
    off += 16;
    let issued_at_unix_ms =
        u64::from_le_bytes(payload[off..off + 8].try_into().expect("len checked"));
    off += 8;
    let exp_unix_ms = u64::from_le_bytes(payload[off..off + 8].try_into().expect("len checked"));
    off += 8;
    let addr_len =
        u16::from_le_bytes(payload[off..off + 2].try_into().expect("len checked")) as usize;
    off += 2;

    if addr_len > MAX_TARGET_ADDR_LEN || off + addr_len != payload.len() {
        return Err(TicketError::Malformed(
            "target_addr length does not match payload".into(),
        ));
    }
    let target_addr = std::str::from_utf8(&payload[off..])
        .map_err(|_| TicketError::Malformed("target_addr is not valid UTF-8".into()))?
        .to_owned();

    Ok((
        kid,
        AttachTicketClaims {
            job_id,
            tenant_id,
            epoch,
            kind,
            session_id,
            target_addr,
            issued_at_unix_ms,
            exp_unix_ms,
        },
    ))
}

// ============================================================================
// RFC 4648 URL-safe base64 (no padding)
// ============================================================================

const B64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };

        out.push(B64URL_ALPHABET[(b0 >> 2) as usize] as char);
        out.push(B64URL_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64URL_ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(B64URL_ALPHABET[(b2 & 0x3f) as usize] as char);
        }
    }
    out
}

fn base64url_decode(input: &str) -> Result<Vec<u8>, TicketError> {
    let bytes = input.as_bytes();
    if bytes.len() % 4 == 1 {
        return Err(TicketError::Malformed(
            "invalid base64url length (mod 4 == 1)".into(),
        ));
    }
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    for chunk in bytes.chunks(4) {
        let mut vals = [0u8; 4];
        for (i, &b) in chunk.iter().enumerate() {
            vals[i] = decode_b64url_char(b)?;
        }
        out.push((vals[0] << 2) | (vals[1] >> 4));
        if chunk.len() == 2 {
            if vals[1] & 0x0f != 0 {
                return Err(TicketError::Malformed(
                    "non-canonical base64url trailing bits".into(),
                ));
            }
        } else if chunk.len() == 3 {
            if vals[2] & 0x03 != 0 {
                return Err(TicketError::Malformed(
                    "non-canonical base64url trailing bits".into(),
                ));
            }
            out.push((vals[1] << 4) | (vals[2] >> 2));
        } else {
            out.push((vals[1] << 4) | (vals[2] >> 2));
            out.push((vals[2] << 6) | vals[3]);
        }
    }
    Ok(out)
}

fn decode_b64url_char(b: u8) -> Result<u8, TicketError> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'-' => Ok(62),
        b'_' => Ok(63),
        _ => Err(TicketError::Malformed(format!(
            "invalid base64url byte 0x{b:02x}"
        ))),
    }
}
