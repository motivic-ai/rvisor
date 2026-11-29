#![forbid(unsafe_code)]

//! Plain-data serializable TLS 1.3 record layer (`SerializableTls13State` + `Tls13RecordLayer`).
//!
//! Designed directly for rvisor's table-based snapshot model (`rvisor-kernel-table`):
//! - Fixed-size, plain-data binary row encoding (`TLS13_ROW_BYTES = 216` bytes for full
//!   traffic-secret + pre-derived key/IV state, or `TLS13_COMPACT_SECRET_ROW_BYTES = 120`
//!   bytes when storing only `(cipher_suite, client_app_traffic_secret, server_app_traffic_secret,
//!   read_seq, write_seq)` and re-deriving `(key, iv)` via HKDF on restore!).
//! - **Transient manifests** (moves & blue-green warden upgrades) preserve live TLS 1.3
//!   traffic secrets and exact `read_seq` / `write_seq` counters.
//! - **Durable manifests** (stop, fork, template, pass) unconditionally strip and zeroize
//!   ALL secret material and mark the connection `Reset` so resuming a durable snapshot
//!   twice can NEVER reuse `(key, seq)`.
//! - Supports full RFC 8446 §4.6.3 `KeyUpdate` (both `update_not_requested = 0` and
//!   `update_requested = 1`) whenever `has_traffic_secrets == true` (Option A2, or A1+KeyLog),
//!   and cleanly returns `RecordLayerError::KeyUpdateUnsupportedWithoutTrafficSecrets` when
//!   populated only from `rustls::ConnectionTrafficSecrets` (raw `(key, iv)` without HKDF
//!   traffic secrets).

use zeroize::Zeroize;

use crate::crypto_backend::{
    AeadBackend, AeadCipher, CryptoError, SecretBuf, Tls13CipherSuite, derive_traffic_key_and_iv,
    ratchet_traffic_secret,
};

/// TLS record content types (RFC 8446 §5.1).
pub const CONTENT_TYPE_CHANGE_CIPHER_SPEC: u8 = 20;
pub const CONTENT_TYPE_ALERT: u8 = 21;
pub const CONTENT_TYPE_HANDSHAKE: u8 = 22;
pub const CONTENT_TYPE_APPLICATION_DATA: u8 = 23;

/// TLS 1.3 HandshakeType::KeyUpdate (RFC 8446 §4).
pub const HANDSHAKE_TYPE_KEY_UPDATE: u8 = 24;

/// Maximum TLS 1.3 inner plaintext length per record (RFC 8446 §5.1).
pub const MAX_TLS13_PLAINTEXT_LEN: usize = 16_384;

/// Maximum TLS 1.3 encrypted record payload length (plaintext + 1 byte type + 16 byte tag + up to 255 padding).
pub const MAX_TLS13_CIPHERTEXT_LEN: usize = 16_384 + 256;

/// TLS 1.3 KeyUpdate request flag (RFC 8446 §4.6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum KeyUpdateRequest {
    UpdateNotRequested = 0,
    UpdateRequested = 1,
}

impl KeyUpdateRequest {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::UpdateNotRequested),
            1 => Some(Self::UpdateRequested),
            _ => None,
        }
    }
}

/// Snapshot manifest kind controlling whether TLS secrets may be persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotKind {
    /// Live migration or blue-green warden upgrade (single-use, carries TLS secrets).
    Transient,
    /// Stop, fork, template, or spot pass (reusable, MUST strip & zeroize ALL TLS secrets).
    Durable,
}

/// Lifecycle state of a serialized TLS 1.3 connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TlsConnStatus {
    /// Live established TLS 1.3 record layer with active keys.
    Active = 1,
    /// Connection was reset (durable snapshot strip, clone reset, or mid-handshake freeze timeout).
    Reset = 2,
    /// Cleanly closed via `close_notify`.
    Closed = 3,
}

impl TlsConnStatus {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Active),
            2 => Some(Self::Reset),
            3 => Some(Self::Closed),
            _ => None,
        }
    }
}

/// Exact fixed byte size of the compact secret-only binary row (Option A2 table row).
/// Layout (120 bytes, no padding holes):
/// - `version: u8` (1)
/// - `status: u8` (1)
/// - `flags: u8` (1) — bit 0: `has_traffic_secrets`, bit 1: `has_raw_keys`
/// - `secret_len: u8` (1) — 32 or 48
/// - `cipher_suite: u16` (2)
/// - `key_update_generation: u16` (2)
/// - `read_seq: u64` (8)
/// - `write_seq: u64` (8)
/// - `client_app_traffic_secret: [u8; 48]` (48)
/// - `server_app_traffic_secret: [u8; 48]` (48)
///
/// Total = 1 + 1 + 1 + 1 + 2 + 2 + 8 + 8 + 48 + 48 = 120 bytes!
pub const COMPACT_ROW_BYTES: usize = 120;

/// Exact fixed byte size of the full binary row (also carries derived `(key, iv)` for
/// Option A1 where traffic secrets are absent, or to skip HKDF on restore).
/// Layout = 120 + 2 * (32 + 12) + 2 = 210 -> padded to 216 bytes (8-byte aligned).
pub const FULL_ROW_BYTES: usize = 216;

/// Plain-data serializable TLS 1.3 connection state (no heap pointers, no host fds).
///
/// Zeroized automatically on drop so secrets do not linger in freed memory.
#[derive(Clone, Zeroize)]
#[zeroize(drop)]
pub struct SerializableTls13State {
    pub status: u8,
    pub cipher_suite: u16,
    pub has_traffic_secrets: bool,
    pub secret_len: u8,
    pub key_len: u8,
    pub key_update_generation: u16,
    pub read_seq: u64,
    pub write_seq: u64,
    /// RFC 8446 `client_application_traffic_secret_N` (all zeros if unavailable, e.g. Option A1).
    pub client_app_traffic_secret: [u8; 48],
    /// RFC 8446 `server_application_traffic_secret_N` (all zeros if unavailable, e.g. Option A1).
    pub server_app_traffic_secret: [u8; 48],
    /// Pre-derived RX AEAD key (client->server for server side).
    pub rx_key: [u8; 32],
    /// Pre-derived RX 12-byte IV.
    pub rx_iv: [u8; 12],
    /// Pre-derived TX AEAD key (server->client for server side).
    pub tx_key: [u8; 32],
    /// Pre-derived TX 12-byte IV.
    pub tx_iv: [u8; 12],
}

impl core::fmt::Debug for SerializableTls13State {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SerializableTls13State")
            .field("status", &self.status)
            .field("cipher_suite", &format_args!("0x{:04x}", self.cipher_suite))
            .field("has_traffic_secrets", &self.has_traffic_secrets)
            .field("key_update_generation", &self.key_update_generation)
            .field("read_seq", &self.read_seq)
            .field("write_seq", &self.write_seq)
            .field("secrets", &"[REDACTED]")
            .finish()
    }
}

impl SerializableTls13State {
    /// Creates active state from full TLS 1.3 application traffic secrets (Option A2 / KeyLog).
    pub fn from_traffic_secrets(
        suite: Tls13CipherSuite,
        client_secret: &SecretBuf,
        server_secret: &SecretBuf,
        read_seq: u64,
        write_seq: u64,
    ) -> Self {
        let (rx_key, klen, rx_iv) = derive_traffic_key_and_iv(suite, client_secret.as_slice());
        let (tx_key, _, tx_iv) = derive_traffic_key_and_iv(suite, server_secret.as_slice());
        Self {
            status: TlsConnStatus::Active as u8,
            cipher_suite: suite.wire_id(),
            has_traffic_secrets: true,
            secret_len: suite.hash_len() as u8,
            key_len: klen,
            key_update_generation: 0,
            read_seq,
            write_seq,
            client_app_traffic_secret: client_secret.bytes,
            server_app_traffic_secret: server_secret.bytes,
            rx_key,
            rx_iv,
            tx_key,
            tx_iv,
        }
    }

    /// Creates active state from raw derived `(key, iv)` only (Option A1 `dangerous_extract_secrets`).
    /// Because the underlying HKDF application traffic secrets are NOT exposed by `rustls`,
    /// `has_traffic_secrets` is `false` and `KeyUpdate` cannot be performed after extraction.
    pub fn from_raw_keys_only(
        suite: Tls13CipherSuite,
        rx_key_slice: &[u8],
        rx_iv: [u8; 12],
        read_seq: u64,
        tx_key_slice: &[u8],
        tx_iv: [u8; 12],
        write_seq: u64,
    ) -> Self {
        let mut rx_key = [0u8; 32];
        let mut tx_key = [0u8; 32];
        rx_key[..rx_key_slice.len()].copy_from_slice(rx_key_slice);
        tx_key[..tx_key_slice.len()].copy_from_slice(tx_key_slice);
        Self {
            status: TlsConnStatus::Active as u8,
            cipher_suite: suite.wire_id(),
            has_traffic_secrets: false,
            secret_len: 0,
            key_len: suite.key_len() as u8,
            key_update_generation: 0,
            read_seq,
            write_seq,
            client_app_traffic_secret: [0u8; 48],
            server_app_traffic_secret: [0u8; 48],
            rx_key,
            rx_iv,
            tx_key,
            tx_iv,
        }
    }

    /// Creates a stripped/reset state (for durable snapshots or timed-out mid-handshake connections).
    pub fn reset_state() -> Self {
        Self {
            status: TlsConnStatus::Reset as u8,
            cipher_suite: 0,
            has_traffic_secrets: false,
            secret_len: 0,
            key_len: 0,
            key_update_generation: 0,
            read_seq: 0,
            write_seq: 0,
            client_app_traffic_secret: [0u8; 48],
            server_app_traffic_secret: [0u8; 48],
            rx_key: [0u8; 32],
            rx_iv: [0u8; 12],
            tx_key: [0u8; 32],
            tx_iv: [0u8; 12],
        }
    }

    /// Produces a snapshot copy according to `kind`:
    /// - `Transient`: preserves live secrets & sequence numbers.
    /// - `Durable`: strips and zeroes ALL TLS secrets and marks the connection `Reset`.
    pub fn for_snapshot(&self, kind: SnapshotKind) -> Self {
        match kind {
            SnapshotKind::Transient => self.clone(),
            SnapshotKind::Durable => Self::reset_state(),
        }
    }

    /// Encodes into the compact 120-byte fixed-size table row (requires `has_traffic_secrets`
    /// or `Reset`/`Closed` status).
    pub fn encode_compact(&self) -> Result<[u8; COMPACT_ROW_BYTES], RecordLayerError> {
        if self.status == TlsConnStatus::Active as u8 && !self.has_traffic_secrets {
            return Err(RecordLayerError::KeyUpdateUnsupportedWithoutTrafficSecrets);
        }
        let mut buf = [0u8; COMPACT_ROW_BYTES];
        buf[0] = 1; // schema version 1
        buf[1] = self.status;
        buf[2] = u8::from(self.has_traffic_secrets);
        buf[3] = self.secret_len;
        buf[4..6].copy_from_slice(&self.cipher_suite.to_le_bytes());
        buf[6..8].copy_from_slice(&self.key_update_generation.to_le_bytes());
        buf[8..16].copy_from_slice(&self.read_seq.to_le_bytes());
        buf[16..24].copy_from_slice(&self.write_seq.to_le_bytes());
        if self.status == TlsConnStatus::Active as u8 {
            buf[24..72].copy_from_slice(&self.client_app_traffic_secret);
            buf[72..120].copy_from_slice(&self.server_app_traffic_secret);
        }
        Ok(buf)
    }

    /// Decodes from the compact 120-byte table row, re-deriving `(key, iv)` via HKDF.
    pub fn decode_compact(buf: &[u8; COMPACT_ROW_BYTES]) -> Result<Self, RecordLayerError> {
        if buf[0] != 1 {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let status = TlsConnStatus::from_u8(buf[1]).ok_or(RecordLayerError::CorruptSnapshot)?;
        if status != TlsConnStatus::Active {
            let mut st = Self::reset_state();
            st.status = status as u8;
            return Ok(st);
        }
        let has_traffic_secrets = (buf[2] & 1) != 0;
        let secret_len = buf[3];
        let suite = Tls13CipherSuite::from_wire_id(u16::from_le_bytes([buf[4], buf[5]]))
            .ok_or(RecordLayerError::CorruptSnapshot)?;
        if !has_traffic_secrets || secret_len as usize != suite.hash_len() {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let key_update_generation = u16::from_le_bytes([buf[6], buf[7]]);
        let read_seq = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let write_seq = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let mut client_sec = [0u8; 48];
        let mut server_sec = [0u8; 48];
        client_sec.copy_from_slice(&buf[24..72]);
        server_sec.copy_from_slice(&buf[72..120]);
        let (rx_key, klen, rx_iv) =
            derive_traffic_key_and_iv(suite, &client_sec[..secret_len as usize]);
        let (tx_key, _, tx_iv) =
            derive_traffic_key_and_iv(suite, &server_sec[..secret_len as usize]);
        Ok(Self {
            status: TlsConnStatus::Active as u8,
            cipher_suite: suite.wire_id(),
            has_traffic_secrets: true,
            secret_len,
            key_len: klen,
            key_update_generation,
            read_seq,
            write_seq,
            client_app_traffic_secret: client_sec,
            server_app_traffic_secret: server_sec,
            rx_key,
            rx_iv,
            tx_key,
            tx_iv,
        })
    }

    /// Encodes into the full 216-byte fixed-size table row (supports BOTH Option A1 raw-key-only
    /// state and Option A2 full traffic-secret + pre-derived key/IV state).
    pub fn encode_full(&self, kind: SnapshotKind) -> [u8; FULL_ROW_BYTES] {
        let mut buf = [0u8; FULL_ROW_BYTES];
        buf[0] = 1; // schema version 1
        match kind {
            SnapshotKind::Durable => {
                // Strictly strip & zeroize all secrets and mark Reset.
                buf[1] = TlsConnStatus::Reset as u8;
                return buf;
            }
            SnapshotKind::Transient => {}
        }
        buf[1] = self.status;
        buf[2] = u8::from(self.has_traffic_secrets);
        buf[3] = self.secret_len;
        buf[4] = self.key_len;
        buf[6..8].copy_from_slice(&self.cipher_suite.to_le_bytes());
        buf[8..10].copy_from_slice(&self.key_update_generation.to_le_bytes());
        buf[16..24].copy_from_slice(&self.read_seq.to_le_bytes());
        buf[24..32].copy_from_slice(&self.write_seq.to_le_bytes());
        if self.status == TlsConnStatus::Active as u8 {
            buf[32..80].copy_from_slice(&self.client_app_traffic_secret);
            buf[80..128].copy_from_slice(&self.server_app_traffic_secret);
            buf[128..160].copy_from_slice(&self.rx_key);
            buf[160..172].copy_from_slice(&self.rx_iv);
            buf[172..204].copy_from_slice(&self.tx_key);
            buf[204..216].copy_from_slice(&self.tx_iv);
        }
        buf
    }

    /// Decodes from the full 216-byte table row (no HKDF needed on restore!).
    pub fn decode_full(buf: &[u8; FULL_ROW_BYTES]) -> Result<Self, RecordLayerError> {
        if buf[0] != 1 {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let status = TlsConnStatus::from_u8(buf[1]).ok_or(RecordLayerError::CorruptSnapshot)?;
        if status != TlsConnStatus::Active {
            let mut st = Self::reset_state();
            st.status = status as u8;
            return Ok(st);
        }
        let has_traffic_secrets = (buf[2] & 1) != 0;
        let secret_len = buf[3];
        let key_len = buf[4];
        let cipher_suite = u16::from_le_bytes([buf[6], buf[7]]);
        let suite = Tls13CipherSuite::from_wire_id(cipher_suite)
            .ok_or(RecordLayerError::CorruptSnapshot)?;
        if key_len as usize != suite.key_len() {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let key_update_generation = u16::from_le_bytes([buf[8], buf[9]]);
        let read_seq = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let write_seq = u64::from_le_bytes(buf[24..32].try_into().unwrap());

        let mut client_app_traffic_secret = [0u8; 48];
        let mut server_app_traffic_secret = [0u8; 48];
        let mut rx_key = [0u8; 32];
        let mut rx_iv = [0u8; 12];
        let mut tx_key = [0u8; 32];
        let mut tx_iv = [0u8; 12];
        client_app_traffic_secret.copy_from_slice(&buf[32..80]);
        server_app_traffic_secret.copy_from_slice(&buf[80..128]);
        rx_key.copy_from_slice(&buf[128..160]);
        rx_iv.copy_from_slice(&buf[160..172]);
        tx_key.copy_from_slice(&buf[172..204]);
        tx_iv.copy_from_slice(&buf[204..216]);

        Ok(Self {
            status: TlsConnStatus::Active as u8,
            cipher_suite,
            has_traffic_secrets,
            secret_len,
            key_len,
            key_update_generation,
            read_seq,
            write_seq,
            client_app_traffic_secret,
            server_app_traffic_secret,
            rx_key,
            rx_iv,
            tx_key,
            tx_iv,
        })
    }
}

/// Errors emitted by `Tls13RecordLayer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordLayerError {
    /// Connection was reset (e.g. restored from durable snapshot or frozen mid-handshake).
    ConnectionReset,
    /// Connection already closed cleanly via `close_notify`.
    ConnectionClosed,
    /// Underlying AEAD decryption/authentication failed (bad record MAC).
    BadRecordMac,
    /// Malformed TLS record header or inner content type.
    DecodeError(&'static str),
    /// TLS record exceeded RFC 8446 size limits.
    RecordOverflow,
    /// Sequence number exhausted (2^64-1) or confidentiality limit reached without KeyUpdate.
    SequenceExhausted,
    /// Peer sent a `KeyUpdate` (or caller requested one), but this record layer was initialized
    /// from raw `(key, iv)` only (e.g., `rustls::dangerous_extract_secrets`) and lacks the
    /// HKDF application traffic secret required by RFC 8446 §7.2!
    KeyUpdateUnsupportedWithoutTrafficSecrets,
    /// Peer sent a fatal TLS alert `(level, description)`.
    PeerAlert { level: u8, description: u8 },
    /// Corrupt or version-mismatched serialized snapshot row.
    CorruptSnapshot,
    /// Crypto backend error.
    Crypto(CryptoError),
}

impl core::fmt::Display for RecordLayerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for RecordLayerError {}

/// Outcome of processing a single decrypted TLS 1.3 record from the peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecryptedRecord {
    /// Application data plaintext bytes for the guest.
    ApplicationData(Vec<u8>),
    /// Peer sent `KeyUpdate(update_not_requested)`: RX traffic key has already been ratcheted.
    KeyUpdatedRxOnly,
    /// Peer sent `KeyUpdate(update_requested)`: RX traffic key has been ratcheted, AND the
    /// returned TLS record bytes MUST be transmitted to the peer (our `KeyUpdate(update_not_requested)`
    /// encrypted under the old TX key, after which our TX key has already been ratcheted!).
    KeyUpdatedRxAndTx { response_record: Vec<u8> },
    /// Peer sent `close_notify` alert.
    CloseNotify,
    /// Middlebox compatibility dummy ChangeCipherSpec (ignored).
    IgnoredCcs,
}

/// Computes RFC 8446 §5.3 per-record nonce: `iv XOR (0u32 || seq_be)`.
#[inline]
pub fn compute_tls13_nonce(iv: &[u8; 12], seq: u64) -> [u8; 12] {
    let mut nonce = *iv;
    let seq_bytes = seq.to_be_bytes();
    for i in 0..8 {
        nonce[4 + i] ^= seq_bytes[i];
    }
    nonce
}

/// Live TLS 1.3 record layer backed by plain-data `SerializableTls13State` + cached AEAD ciphers.
pub struct Tls13RecordLayer {
    state: SerializableTls13State,
    suite: Option<Tls13CipherSuite>,
    backend: AeadBackend,
    rx_cipher: Option<AeadCipher>,
    tx_cipher: Option<AeadCipher>,
    /// Leftover partial ciphertext bytes buffered between TCP reads.
    rx_deframer: Vec<u8>,
}

impl Tls13RecordLayer {
    /// Restores a live record layer from plain-data `SerializableTls13State`.
    /// If the state is `Reset` or `Closed` (e.g. from a durable snapshot), no ciphers are
    /// instantiated and any subsequent read/write returns `ConnectionReset`/`ConnectionClosed`.
    pub fn from_state(
        state: SerializableTls13State,
        backend: AeadBackend,
    ) -> Result<Self, RecordLayerError> {
        let status =
            TlsConnStatus::from_u8(state.status).ok_or(RecordLayerError::CorruptSnapshot)?;
        if status != TlsConnStatus::Active {
            return Ok(Self {
                state,
                suite: None,
                backend,
                rx_cipher: None,
                tx_cipher: None,
                rx_deframer: Vec::new(),
            });
        }
        let suite = Tls13CipherSuite::from_wire_id(state.cipher_suite)
            .ok_or(RecordLayerError::CorruptSnapshot)?;
        let klen = suite.key_len();
        let rx_cipher = AeadCipher::new(backend, suite, &state.rx_key[..klen])
            .map_err(RecordLayerError::Crypto)?;
        let tx_cipher = AeadCipher::new(backend, suite, &state.tx_key[..klen])
            .map_err(RecordLayerError::Crypto)?;
        Ok(Self {
            state,
            suite: Some(suite),
            backend,
            rx_cipher: Some(rx_cipher),
            tx_cipher: Some(tx_cipher),
            rx_deframer: Vec::new(),
        })
    }

    /// Exports the plain-data state for a transient or durable snapshot.
    /// Note: any partial unparsed ciphertext bytes in `rx_deframer` are returned separately
    /// for transient moves (or empty if parked at a record boundary).
    pub fn snapshot(&self, kind: SnapshotKind) -> SerializableTls13State {
        self.state.for_snapshot(kind)
    }

    pub fn status(&self) -> TlsConnStatus {
        TlsConnStatus::from_u8(self.state.status).unwrap_or(TlsConnStatus::Reset)
    }

    pub fn read_seq(&self) -> u64 {
        self.state.read_seq
    }

    pub fn write_seq(&self) -> u64 {
        self.state.write_seq
    }

    pub fn key_update_generation(&self) -> u16 {
        self.state.key_update_generation
    }

    pub fn has_traffic_secrets(&self) -> bool {
        self.state.has_traffic_secrets
    }

    pub fn cipher_suite(&self) -> Option<Tls13CipherSuite> {
        self.suite
    }

    /// Takes any unconsumed raw ciphertext bytes currently buffered in the deframer.
    pub fn take_buffered_rx_ciphertext(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.rx_deframer)
    }

    /// Re-injects buffered raw ciphertext bytes (e.g. from handshake pipelining or migration).
    pub fn push_rx_ciphertext(&mut self, bytes: &[u8]) {
        self.rx_deframer.extend_from_slice(bytes);
    }

    fn ensure_active(&self) -> Result<(), RecordLayerError> {
        match self.status() {
            TlsConnStatus::Active => Ok(()),
            TlsConnStatus::Reset => Err(RecordLayerError::ConnectionReset),
            TlsConnStatus::Closed => Err(RecordLayerError::ConnectionClosed),
        }
    }

    /// Encrypts a single TLS 1.3 record with the given inner content type and appends the
    /// complete wire TLSCiphertext record (5-byte header + ciphertext + 16-byte tag) into `out`.
    pub fn encrypt_record_into(
        &mut self,
        inner_content_type: u8,
        plaintext: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), RecordLayerError> {
        self.ensure_active()?;
        if plaintext.len() > MAX_TLS13_PLAINTEXT_LEN {
            return Err(RecordLayerError::RecordOverflow);
        }
        let seq = self.state.write_seq;
        if seq == u64::MAX {
            return Err(RecordLayerError::SequenceExhausted);
        }
        let tx_cipher = self
            .tx_cipher
            .as_ref()
            .ok_or(RecordLayerError::ConnectionReset)?;

        let encrypted_len = plaintext.len() + 1 + 16;
        let header = [
            CONTENT_TYPE_APPLICATION_DATA,
            0x03,
            0x03,
            (encrypted_len >> 8) as u8,
            (encrypted_len & 0xff) as u8,
        ];

        let start = out.len();
        out.reserve(5 + encrypted_len);
        out.extend_from_slice(&header);
        out.extend_from_slice(plaintext);
        out.push(inner_content_type);

        let nonce = compute_tls13_nonce(&self.state.tx_iv, seq);
        let payload_slice = &mut out[start + 5..];
        let tag = tx_cipher
            .seal_in_place_detached(&nonce, &header, payload_slice)
            .map_err(RecordLayerError::Crypto)?;
        out.extend_from_slice(&tag);

        self.state.write_seq = seq + 1;
        Ok(())
    }

    /// Encrypts arbitrary-length application data, chunking into <= 16 KiB TLS 1.3 records.
    pub fn encrypt_app_data(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, RecordLayerError> {
        self.ensure_active()?;
        let mut out = Vec::with_capacity(plaintext.len() + 32);
        if plaintext.is_empty() {
            self.encrypt_record_into(CONTENT_TYPE_APPLICATION_DATA, &[], &mut out)?;
            return Ok(out);
        }
        for chunk in plaintext.chunks(MAX_TLS13_PLAINTEXT_LEN) {
            self.encrypt_record_into(CONTENT_TYPE_APPLICATION_DATA, chunk, &mut out)?;
        }
        Ok(out)
    }

    /// Encrypts a `close_notify` alert record and transitions the connection to `Closed`.
    pub fn encrypt_close_notify(&mut self) -> Result<Vec<u8>, RecordLayerError> {
        let mut out = Vec::with_capacity(32);
        // AlertLevel::Warning (1), AlertDescription::CloseNotify (0)
        self.encrypt_record_into(CONTENT_TYPE_ALERT, &[1, 0], &mut out)?;
        self.state.status = TlsConnStatus::Closed as u8;
        Ok(out)
    }

    /// Initiates a server-side RFC 8446 §4.6.3 `KeyUpdate`:
    /// 1. Encrypts the 5-byte Handshake `KeyUpdate` message under the CURRENT TX key.
    /// 2. Ratchets `server_app_traffic_secret` via `HKDF-Expand-Label(..., "traffic upd", "")`.
    /// 3. Derives the new TX `(key, iv)`, rebuilds `tx_cipher`, and resets `write_seq = 0`.
    pub fn initiate_key_update(
        &mut self,
        request: KeyUpdateRequest,
    ) -> Result<Vec<u8>, RecordLayerError> {
        self.ensure_active()?;
        if !self.state.has_traffic_secrets {
            return Err(RecordLayerError::KeyUpdateUnsupportedWithoutTrafficSecrets);
        }
        let msg = [HANDSHAKE_TYPE_KEY_UPDATE, 0, 0, 1, request as u8];
        let mut record = Vec::with_capacity(32);
        self.encrypt_record_into(CONTENT_TYPE_HANDSHAKE, &msg, &mut record)?;
        self.ratchet_tx_keys()?;
        Ok(record)
    }

    /// Ratchets the TX traffic secret and resets `write_seq = 0`.
    fn ratchet_tx_keys(&mut self) -> Result<(), RecordLayerError> {
        if !self.state.has_traffic_secrets {
            return Err(RecordLayerError::KeyUpdateUnsupportedWithoutTrafficSecrets);
        }
        let suite = self.suite.ok_or(RecordLayerError::ConnectionReset)?;
        let cur = SecretBuf::from_slice(
            &self.state.server_app_traffic_secret[..self.state.secret_len as usize],
        );
        let next = ratchet_traffic_secret(suite, &cur);
        let (tx_key, klen, tx_iv) = derive_traffic_key_and_iv(suite, next.as_slice());
        self.state.server_app_traffic_secret = next.bytes;
        self.state.tx_key = tx_key;
        self.state.tx_iv = tx_iv;
        self.state.write_seq = 0;
        self.state.key_update_generation = self.state.key_update_generation.wrapping_add(1);
        self.tx_cipher = Some(
            AeadCipher::new(self.backend, suite, &tx_key[..klen as usize])
                .map_err(RecordLayerError::Crypto)?,
        );
        Ok(())
    }

    /// Ratchets the RX traffic secret and resets `read_seq = 0`.
    fn ratchet_rx_keys(&mut self) -> Result<(), RecordLayerError> {
        if !self.state.has_traffic_secrets {
            return Err(RecordLayerError::KeyUpdateUnsupportedWithoutTrafficSecrets);
        }
        let suite = self.suite.ok_or(RecordLayerError::ConnectionReset)?;
        let cur = SecretBuf::from_slice(
            &self.state.client_app_traffic_secret[..self.state.secret_len as usize],
        );
        let next = ratchet_traffic_secret(suite, &cur);
        let (rx_key, klen, rx_iv) = derive_traffic_key_and_iv(suite, next.as_slice());
        self.state.client_app_traffic_secret = next.bytes;
        self.state.rx_key = rx_key;
        self.state.rx_iv = rx_iv;
        self.state.read_seq = 0;
        self.state.key_update_generation = self.state.key_update_generation.wrapping_add(1);
        self.rx_cipher = Some(
            AeadCipher::new(self.backend, suite, &rx_key[..klen as usize])
                .map_err(RecordLayerError::Crypto)?,
        );
        Ok(())
    }

    /// Attempts to deframe and decrypt the next complete TLS 1.3 record from `rx_deframer`.
    /// Returns `Ok(None)` when more ciphertext bytes are needed.
    pub fn try_decrypt_next(&mut self) -> Result<Option<DecryptedRecord>, RecordLayerError> {
        self.ensure_active()?;
        if self.rx_deframer.len() < 5 {
            return Ok(None);
        }
        let header: [u8; 5] = self.rx_deframer[..5].try_into().unwrap();
        let outer_type = header[0];
        let payload_len = u16::from_be_bytes([header[3], header[4]]) as usize;
        if payload_len > MAX_TLS13_CIPHERTEXT_LEN {
            return Err(RecordLayerError::RecordOverflow);
        }
        let total_len = 5 + payload_len;
        if self.rx_deframer.len() < total_len {
            return Ok(None);
        }

        // Consume the complete record from the deframer buffer.
        let mut record_bytes: Vec<u8> = self.rx_deframer.drain(..total_len).collect();

        if outer_type == CONTENT_TYPE_CHANGE_CIPHER_SPEC {
            if payload_len == 1 && record_bytes[5] == 1 {
                return Ok(Some(DecryptedRecord::IgnoredCcs));
            }
            return Err(RecordLayerError::DecodeError("invalid CCS payload"));
        }
        if outer_type != CONTENT_TYPE_APPLICATION_DATA {
            return Err(RecordLayerError::DecodeError(
                "unexpected plaintext outer record type after handshake",
            ));
        }

        let seq = self.state.read_seq;
        if seq == u64::MAX {
            return Err(RecordLayerError::SequenceExhausted);
        }
        let rx_cipher = self
            .rx_cipher
            .as_ref()
            .ok_or(RecordLayerError::ConnectionReset)?;
        let nonce = compute_tls13_nonce(&self.state.rx_iv, seq);

        let pt_len = rx_cipher
            .open_in_place_combined(&nonce, &header, &mut record_bytes[5..])
            .map_err(|_| RecordLayerError::BadRecordMac)?;
        self.state.read_seq = seq + 1;

        // Strip trailing zero padding per RFC 8446 §5.4 to find inner ContentType.
        let inner = &record_bytes[5..5 + pt_len];
        let Some(ct_pos) = inner.iter().rposition(|&b| b != 0) else {
            return Err(RecordLayerError::DecodeError(
                "TLSInnerPlaintext contained only zeros",
            ));
        };
        let inner_type = inner[ct_pos];
        let content = &inner[..ct_pos];

        match inner_type {
            CONTENT_TYPE_APPLICATION_DATA => {
                Ok(Some(DecryptedRecord::ApplicationData(content.to_vec())))
            }
            CONTENT_TYPE_ALERT => {
                if content.len() != 2 {
                    return Err(RecordLayerError::DecodeError("malformed alert length"));
                }
                let level = content[0];
                let description = content[1];
                if description == 0 {
                    // close_notify
                    self.state.status = TlsConnStatus::Closed as u8;
                    Ok(Some(DecryptedRecord::CloseNotify))
                } else {
                    self.state.status = TlsConnStatus::Reset as u8;
                    Err(RecordLayerError::PeerAlert { level, description })
                }
            }
            CONTENT_TYPE_HANDSHAKE => self.handle_post_handshake_message(content),
            _ => Err(RecordLayerError::DecodeError(
                "unexpected inner content type",
            )),
        }
    }

    fn handle_post_handshake_message(
        &mut self,
        content: &[u8],
    ) -> Result<Option<DecryptedRecord>, RecordLayerError> {
        // Post-handshake messages on a server without client auth can only be KeyUpdate (RFC 8446 §4.6.3).
        if content.len() != 5
            || content[0] != HANDSHAKE_TYPE_KEY_UPDATE
            || content[1] != 0
            || content[2] != 0
            || content[3] != 1
        {
            return Err(RecordLayerError::DecodeError(
                "unexpected post-handshake message",
            ));
        }
        let req = KeyUpdateRequest::from_u8(content[4])
            .ok_or(RecordLayerError::DecodeError("invalid KeyUpdateRequest"))?;

        // First ratchet RX keys for all subsequent records from the peer.
        self.ratchet_rx_keys()?;

        match req {
            KeyUpdateRequest::UpdateNotRequested => Ok(Some(DecryptedRecord::KeyUpdatedRxOnly)),
            KeyUpdateRequest::UpdateRequested => {
                // RFC 8446 §4.6.3: respond with KeyUpdate(update_not_requested) encrypted under
                // current TX key, then ratchet TX key.
                let response_record =
                    self.initiate_key_update(KeyUpdateRequest::UpdateNotRequested)?;
                Ok(Some(DecryptedRecord::KeyUpdatedRxAndTx { response_record }))
            }
        }
    }

    /// Raw single-record encrypt benchmark helper operating on a pre-allocated scratch buffer
    /// (zero allocations per record, isolating pure record-layer + AEAD throughput).
    pub fn bench_encrypt_in_place(
        &mut self,
        plaintext: &[u8],
        out_buf: &mut [u8],
    ) -> Result<usize, RecordLayerError> {
        let encrypted_len = plaintext.len() + 1 + 16;
        let total = 5 + encrypted_len;
        let seq = self.state.write_seq;
        let header = [
            CONTENT_TYPE_APPLICATION_DATA,
            0x03,
            0x03,
            (encrypted_len >> 8) as u8,
            (encrypted_len & 0xff) as u8,
        ];
        out_buf[..5].copy_from_slice(&header);
        out_buf[5..5 + plaintext.len()].copy_from_slice(plaintext);
        out_buf[5 + plaintext.len()] = CONTENT_TYPE_APPLICATION_DATA;

        let nonce = compute_tls13_nonce(&self.state.tx_iv, seq);
        let tx_cipher = self.tx_cipher.as_ref().unwrap();
        let tag = tx_cipher
            .seal_in_place_detached(&nonce, &header, &mut out_buf[5..5 + plaintext.len() + 1])
            .map_err(RecordLayerError::Crypto)?;
        out_buf[5 + plaintext.len() + 1..total].copy_from_slice(&tag);
        self.state.write_seq = seq.wrapping_add(1);
        Ok(total)
    }

    /// Raw single-record decrypt benchmark helper operating in place on a wire record buffer.
    pub fn bench_decrypt_in_place(
        &mut self,
        wire_record: &mut [u8],
    ) -> Result<usize, RecordLayerError> {
        let header: [u8; 5] = wire_record[..5].try_into().unwrap();
        let seq = self.state.read_seq;
        let nonce = compute_tls13_nonce(&self.state.rx_iv, seq);
        let rx_cipher = self.rx_cipher.as_ref().unwrap();
        let pt_len = rx_cipher
            .open_in_place_combined(&nonce, &header, &mut wire_record[5..])
            .map_err(|_| RecordLayerError::BadRecordMac)?;
        self.state.read_seq = seq.wrapping_add(1);
        Ok(pt_len - 1)
    }
}
