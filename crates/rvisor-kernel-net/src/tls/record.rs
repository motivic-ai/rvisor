//! Plain-data serializable TLS 1.3 record layer (`SerializableTls13State`,
//! `Tls13RecordLayer`, and `TlsConnTable` with lazy AEAD side-table expansion).
//!
//! Designed directly for rvisor's table-based snapshot model (`rvisor-kernel-table`):
//! - Fixed-size, plain-data binary row encodings with zero heap pointers and no padding holes:
//!   - [`COMPACT_ROW_BYTES`] (`120` bytes): traffic secrets + sequence counters; `(key, iv)`
//!     is re-derived via HKDF lazily on first packet or eagerly on decode.
//!   - [`FULL_ROW_BYTES`] (`216` bytes): traffic secrets + pre-derived `(rx_key, rx_iv,
//!     tx_key, tx_iv)` so restore skips HKDF entirely.
//! - **Transient snapshots** ([`SnapshotKind::Transient`]): live moves and blue-green warden
//!   upgrades preserve exact traffic secrets and `(read_seq, write_seq)`.
//! - **Durable snapshots** ([`SnapshotKind::Durable`]): stop, fork, template, and pass
//!   unconditionally strip and wipe ALL secret material and set [`TlsConnStatus::Reset`]
//!   so dual restores can NEVER reuse `(key, seq)`.
//! - **Blue-green standby guard (Hazard S:D11.1)**: restored standby connections refuse to
//!   encrypt or mutate sequence state (`RecordLayerError::StandbyNotCommitted`) until
//!   `commit_standby()` is called after the old warden is retired.
//! - **Lazy AEAD side-table expansion**: [`TlsConnTable`] keeps expanded `ring` AEAD key
//!   schedules in a non-snapshotted side table, populated on demand on the first RX/TX
//!   packet so restoring 10,000 live TLS connections stays sub-millisecond.

use core::fmt;

use crate::tls::crypto::{
    AeadCipher, CryptoError, SecretBuf, Tls13CipherSuite, derive_traffic_key_and_iv,
    ratchet_traffic_secret, wipe_bytes,
};

/// TLS record content types (RFC 8446 §5.1).
pub const CONTENT_TYPE_CHANGE_CIPHER_SPEC: u8 = 20;
/// TLS Alert content type (RFC 8446 §5.1).
pub const CONTENT_TYPE_ALERT: u8 = 21;
/// TLS Handshake content type (RFC 8446 §5.1).
pub const CONTENT_TYPE_HANDSHAKE: u8 = 22;
/// TLS ApplicationData content type (RFC 8446 §5.1).
pub const CONTENT_TYPE_APPLICATION_DATA: u8 = 23;

/// TLS 1.3 `HandshakeType::KeyUpdate` (RFC 8446 §4).
pub const HANDSHAKE_TYPE_KEY_UPDATE: u8 = 24;

/// Maximum TLS 1.3 inner plaintext length per record (RFC 8446 §5.1).
pub const MAX_TLS13_PLAINTEXT_LEN: usize = 16_384;

/// Maximum TLS 1.3 encrypted record payload length (`plaintext + 1 byte type + 16 byte tag + padding`).
pub const MAX_TLS13_CIPHERTEXT_LEN: usize = 16_384 + 256;

/// Schema version byte written into serialized TLS 1.3 table rows.
const ROW_SCHEMA_VERSION: u8 = 1;

/// Flag bit indicating valid `client_app_traffic_secret` and `server_app_traffic_secret`.
const FLAG_HAS_TRAFFIC_SECRETS: u8 = 1 << 0;
/// Flag bit indicating pre-derived `(rx_key, rx_iv, tx_key, tx_iv)` are present in the row.
const FLAG_HAS_DERIVED_KEYS: u8 = 1 << 1;

/// Upper bound on sparse slot index when decoding a [`TlsTableSnapshotFull`] / [`TlsTableSnapshotCompact`].
const MAX_RESTORE_SLOT_INDEX: usize = 1_048_576;

/// TLS 1.3 `KeyUpdateRequest` flag (RFC 8446 §4.6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum KeyUpdateRequest {
    /// Peer does not need to reply with a `KeyUpdate`.
    UpdateNotRequested = 0,
    /// Peer MUST reply with `KeyUpdate(UpdateNotRequested)` and update its TX key.
    UpdateRequested = 1,
}

impl KeyUpdateRequest {
    /// Parses a wire `KeyUpdateRequest` byte.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::UpdateNotRequested),
            1 => Some(Self::UpdateRequested),
            _ => None,
        }
    }
}

/// Snapshot manifest kind controlling whether TLS secrets may be serialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotKind {
    /// Live migration or blue-green warden upgrade (single-use; carries live secrets).
    Transient,
    /// Stop, fork, template, or spot pass (reusable; MUST strip & zero all TLS secrets).
    Durable,
}

/// Lifecycle state of a serialized TLS 1.3 connection row.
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
    /// Parses a wire status byte.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Active),
            2 => Some(Self::Reset),
            3 => Some(Self::Closed),
            _ => None,
        }
    }
}

/// Exact fixed byte size of the compact secret-only binary table row.
///
/// Layout (120 bytes, no padding holes):
/// - `0`: `version: u8` (`1`)
/// - `1`: `status: u8` (`Active = 1`, `Reset = 2`, `Closed = 3`)
/// - `2`: `flags: u8` (bit 0: `has_traffic_secrets`)
/// - `3`: `secret_len: u8` (`32` or `48`)
/// - `4..6`: `cipher_suite: u16` (LE)
/// - `6..8`: `key_update_generation: u16` (LE)
/// - `8..16`: `read_seq: u64` (LE)
/// - `16..24`: `write_seq: u64` (LE)
/// - `24..72`: `client_app_traffic_secret: [u8; 48]`
/// - `72..120`: `server_app_traffic_secret: [u8; 48]`
pub const COMPACT_ROW_BYTES: usize = 120;

/// Exact fixed byte size of the full binary table row (carries both traffic secrets and
/// pre-derived `(rx_key, rx_iv, tx_key, tx_iv)` so restore skips HKDF).
///
/// Layout (216 bytes, 8-byte aligned):
/// - `0`: `version: u8` (`1`)
/// - `1`: `status: u8`
/// - `2`: `flags: u8` (bit 0: `has_traffic_secrets`, bit 1: `has_derived_keys`)
/// - `3`: `secret_len: u8`
/// - `4`: `key_len: u8`
/// - `5`: reserved (`0`)
/// - `6..8`: `cipher_suite: u16` (LE)
/// - `8..10`: `key_update_generation: u16` (LE)
/// - `10..16`: reserved (`[0; 6]`)
/// - `16..24`: `read_seq: u64` (LE)
/// - `24..32`: `write_seq: u64` (LE)
/// - `32..80`: `client_app_traffic_secret: [u8; 48]`
/// - `80..128`: `server_app_traffic_secret: [u8; 48]`
/// - `128..160`: `rx_key: [u8; 32]`
/// - `160..172`: `rx_iv: [u8; 12]`
/// - `172..204`: `tx_key: [u8; 32]`
/// - `204..216`: `tx_iv: [u8; 12]`
pub const FULL_ROW_BYTES: usize = 216;

/// Plain-data serializable TLS 1.3 connection state (zero heap pointers, zero host FDs).
///
/// Explicitly wipes all secret material on [`Drop`] without `unsafe` via [`wipe_bytes`]
/// (`core::hint::black_box` + `compiler_fence`). [`fmt::Debug`] always redacts all secrets.
#[derive(Clone)]
pub struct SerializableTls13State {
    /// Connection lifecycle status (`TlsConnStatus as u8`).
    pub status: u8,
    /// Negotiated RFC 8446 cipher suite wire identifier (`0x1301`, `0x1302`, `0x1303`).
    pub cipher_suite: u16,
    /// Active length of `client_app_traffic_secret` and `server_app_traffic_secret` (`32` or `48`).
    pub secret_len: u8,
    /// Active length of `rx_key` and `tx_key` (`16` or `32`).
    pub key_len: u8,
    /// Whether `rx_key/rx_iv/tx_key/tx_iv` have already been expanded from the traffic secrets.
    pub keys_derived: bool,
    /// Monotonic count of RX/TX `KeyUpdate` ratchets applied to this connection.
    pub key_update_generation: u16,
    /// Next expected incoming TLS 1.3 record sequence number.
    pub read_seq: u64,
    /// Next outgoing TLS 1.3 record sequence number.
    pub write_seq: u64,
    /// RFC 8446 `client_application_traffic_secret_N` (all zeros when `Reset`/`Closed`).
    pub client_app_traffic_secret: [u8; 48],
    /// RFC 8446 `server_application_traffic_secret_N` (all zeros when `Reset`/`Closed`).
    pub server_app_traffic_secret: [u8; 48],
    /// Pre-derived RX AEAD key (client -> server).
    pub rx_key: [u8; 32],
    /// Pre-derived RX 12-byte IV.
    pub rx_iv: [u8; 12],
    /// Pre-derived TX AEAD key (server -> client).
    pub tx_key: [u8; 32],
    /// Pre-derived TX 12-byte IV.
    pub tx_iv: [u8; 12],
}

impl Drop for SerializableTls13State {
    fn drop(&mut self) {
        wipe_bytes(&mut self.client_app_traffic_secret);
        wipe_bytes(&mut self.server_app_traffic_secret);
        wipe_bytes(&mut self.rx_key);
        wipe_bytes(&mut self.rx_iv);
        wipe_bytes(&mut self.tx_key);
        wipe_bytes(&mut self.tx_iv);
        self.status = 0;
        self.cipher_suite = 0;
        self.secret_len = 0;
        self.key_len = 0;
        self.keys_derived = false;
        self.key_update_generation = 0;
        self.read_seq = 0;
        self.write_seq = 0;
    }
}

impl fmt::Debug for SerializableTls13State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SerializableTls13State")
            .field("status", &self.status)
            .field("cipher_suite", &format_args!("0x{:04x}", self.cipher_suite))
            .field("secret_len", &self.secret_len)
            .field("key_len", &self.key_len)
            .field("keys_derived", &self.keys_derived)
            .field("key_update_generation", &self.key_update_generation)
            .field("read_seq", &self.read_seq)
            .field("write_seq", &self.write_seq)
            .field("client_app_traffic_secret", &"[REDACTED]")
            .field("server_app_traffic_secret", &"[REDACTED]")
            .field("rx_key", &"[REDACTED]")
            .field("rx_iv", &"[REDACTED]")
            .field("tx_key", &"[REDACTED]")
            .field("tx_iv", &"[REDACTED]")
            .finish()
    }
}

impl SerializableTls13State {
    /// Creates an active state from full TLS 1.3 application traffic secrets and pre-derives
    /// `(rx_key, rx_iv, tx_key, tx_iv)`.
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
            secret_len: suite.hash_len() as u8,
            key_len: klen,
            keys_derived: true,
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

    /// Creates a stripped, all-zero `Reset` state (for durable snapshots or freeze timeouts).
    pub const fn reset_state() -> Self {
        Self {
            status: TlsConnStatus::Reset as u8,
            cipher_suite: 0,
            secret_len: 0,
            key_len: 0,
            keys_derived: false,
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

    /// Returns a snapshot copy governed by `kind`:
    /// - [`SnapshotKind::Transient`]: preserves live traffic secrets and sequence counters.
    /// - [`SnapshotKind::Durable`]: strips and zeroes ALL secrets and marks [`TlsConnStatus::Reset`].
    pub fn for_snapshot(&self, kind: SnapshotKind) -> Self {
        match kind {
            SnapshotKind::Transient => self.clone(),
            SnapshotKind::Durable => Self::reset_state(),
        }
    }

    /// Ensures `(rx_key, rx_iv, tx_key, tx_iv)` are derived from the traffic secrets.
    pub(crate) fn ensure_keys_derived(&mut self) -> Result<Tls13CipherSuite, RecordLayerError> {
        let suite = Tls13CipherSuite::from_wire_id(self.cipher_suite)
            .ok_or(RecordLayerError::CorruptSnapshot)?;
        if !self.keys_derived {
            let slen = suite.hash_len();
            if self.secret_len as usize != slen {
                return Err(RecordLayerError::CorruptSnapshot);
            }
            let (rx_key, klen, rx_iv) =
                derive_traffic_key_and_iv(suite, &self.client_app_traffic_secret[..slen]);
            let (tx_key, _, tx_iv) =
                derive_traffic_key_and_iv(suite, &self.server_app_traffic_secret[..slen]);
            self.rx_key = rx_key;
            self.rx_iv = rx_iv;
            self.tx_key = tx_key;
            self.tx_iv = tx_iv;
            self.key_len = klen;
            self.keys_derived = true;
        }
        Ok(suite)
    }

    /// Encodes into the compact 120-byte fixed-size table row.
    ///
    /// When `kind == SnapshotKind::Durable`, all secret bytes are unconditionally zeroed
    /// and status is written as [`TlsConnStatus::Reset`].
    pub fn encode_compact(&self, kind: SnapshotKind) -> [u8; COMPACT_ROW_BYTES] {
        let mut buf = [0u8; COMPACT_ROW_BYTES];
        buf[0] = ROW_SCHEMA_VERSION;
        if kind == SnapshotKind::Durable {
            buf[1] = TlsConnStatus::Reset as u8;
            return buf;
        }
        buf[1] = self.status;
        if self.status != TlsConnStatus::Active as u8 {
            return buf;
        }
        buf[2] = FLAG_HAS_TRAFFIC_SECRETS;
        buf[3] = self.secret_len;
        buf[4..6].copy_from_slice(&self.cipher_suite.to_le_bytes());
        buf[6..8].copy_from_slice(&self.key_update_generation.to_le_bytes());
        buf[8..16].copy_from_slice(&self.read_seq.to_le_bytes());
        buf[16..24].copy_from_slice(&self.write_seq.to_le_bytes());
        buf[24..72].copy_from_slice(&self.client_app_traffic_secret);
        buf[72..120].copy_from_slice(&self.server_app_traffic_secret);
        buf
    }

    /// Decodes from a compact 120-byte table row WITHOUT running HKDF yet (`keys_derived = false`).
    ///
    /// Keys and AEAD schedules are then derived lazily on the connection's first RX/TX packet.
    pub fn decode_compact_deferred(
        buf: &[u8; COMPACT_ROW_BYTES],
    ) -> Result<Self, RecordLayerError> {
        if buf[0] != ROW_SCHEMA_VERSION {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let status = TlsConnStatus::from_u8(buf[1]).ok_or(RecordLayerError::CorruptSnapshot)?;
        if status != TlsConnStatus::Active {
            let mut st = Self::reset_state();
            st.status = status as u8;
            return Ok(st);
        }
        let has_secrets = (buf[2] & FLAG_HAS_TRAFFIC_SECRETS) != 0;
        let secret_len = buf[3];
        let suite = Tls13CipherSuite::from_wire_id(u16::from_le_bytes([buf[4], buf[5]]))
            .ok_or(RecordLayerError::CorruptSnapshot)?;
        if !has_secrets || secret_len as usize != suite.hash_len() {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let key_update_generation = u16::from_le_bytes([buf[6], buf[7]]);
        let read_seq = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let write_seq = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let mut client_sec = [0u8; 48];
        let mut server_sec = [0u8; 48];
        client_sec.copy_from_slice(&buf[24..72]);
        server_sec.copy_from_slice(&buf[72..120]);
        Ok(Self {
            status: TlsConnStatus::Active as u8,
            cipher_suite: suite.wire_id(),
            secret_len,
            key_len: suite.key_len() as u8,
            keys_derived: false,
            key_update_generation,
            read_seq,
            write_seq,
            client_app_traffic_secret: client_sec,
            server_app_traffic_secret: server_sec,
            rx_key: [0u8; 32],
            rx_iv: [0u8; 12],
            tx_key: [0u8; 32],
            tx_iv: [0u8; 12],
        })
    }

    /// Decodes from a compact 120-byte table row and eagerly derives `(rx_key, rx_iv, tx_key, tx_iv)`.
    pub fn decode_compact(buf: &[u8; COMPACT_ROW_BYTES]) -> Result<Self, RecordLayerError> {
        let mut st = Self::decode_compact_deferred(buf)?;
        if st.status == TlsConnStatus::Active as u8 {
            st.ensure_keys_derived()?;
        }
        Ok(st)
    }

    /// Encodes into the full 216-byte fixed-size table row.
    ///
    /// When `kind == SnapshotKind::Durable`, all secret bytes are unconditionally zeroed
    /// and status is written as [`TlsConnStatus::Reset`].
    pub fn encode_full(&self, kind: SnapshotKind) -> [u8; FULL_ROW_BYTES] {
        let mut buf = [0u8; FULL_ROW_BYTES];
        buf[0] = ROW_SCHEMA_VERSION;
        if kind == SnapshotKind::Durable {
            buf[1] = TlsConnStatus::Reset as u8;
            return buf;
        }
        buf[1] = self.status;
        if self.status != TlsConnStatus::Active as u8 {
            return buf;
        }
        buf[2] = FLAG_HAS_TRAFFIC_SECRETS | FLAG_HAS_DERIVED_KEYS;
        buf[3] = self.secret_len;
        buf[4] = self.key_len;
        buf[6..8].copy_from_slice(&self.cipher_suite.to_le_bytes());
        buf[8..10].copy_from_slice(&self.key_update_generation.to_le_bytes());
        buf[16..24].copy_from_slice(&self.read_seq.to_le_bytes());
        buf[24..32].copy_from_slice(&self.write_seq.to_le_bytes());
        buf[32..80].copy_from_slice(&self.client_app_traffic_secret);
        buf[80..128].copy_from_slice(&self.server_app_traffic_secret);
        if self.keys_derived {
            buf[128..160].copy_from_slice(&self.rx_key);
            buf[160..172].copy_from_slice(&self.rx_iv);
            buf[172..204].copy_from_slice(&self.tx_key);
            buf[204..216].copy_from_slice(&self.tx_iv);
        } else if let Some(suite) = Tls13CipherSuite::from_wire_id(self.cipher_suite) {
            let slen = suite.hash_len();
            let (mut rx_key, klen, mut rx_iv) =
                derive_traffic_key_and_iv(suite, &self.client_app_traffic_secret[..slen]);
            let (mut tx_key, _, mut tx_iv) =
                derive_traffic_key_and_iv(suite, &self.server_app_traffic_secret[..slen]);
            buf[4] = klen;
            buf[128..160].copy_from_slice(&rx_key);
            buf[160..172].copy_from_slice(&rx_iv);
            buf[172..204].copy_from_slice(&tx_key);
            buf[204..216].copy_from_slice(&tx_iv);
            wipe_bytes(&mut rx_key);
            wipe_bytes(&mut rx_iv);
            wipe_bytes(&mut tx_key);
            wipe_bytes(&mut tx_iv);
        }
        buf
    }

    /// Decodes from a full 216-byte table row (no HKDF needed on restore).
    pub fn decode_full(buf: &[u8; FULL_ROW_BYTES]) -> Result<Self, RecordLayerError> {
        if buf[0] != ROW_SCHEMA_VERSION {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let status = TlsConnStatus::from_u8(buf[1]).ok_or(RecordLayerError::CorruptSnapshot)?;
        if status != TlsConnStatus::Active {
            let mut st = Self::reset_state();
            st.status = status as u8;
            return Ok(st);
        }
        let flags = buf[2];
        let secret_len = buf[3];
        let key_len = buf[4];
        let cipher_suite = u16::from_le_bytes([buf[6], buf[7]]);
        let suite = Tls13CipherSuite::from_wire_id(cipher_suite)
            .ok_or(RecordLayerError::CorruptSnapshot)?;
        if (flags & FLAG_HAS_TRAFFIC_SECRETS) == 0
            || (flags & FLAG_HAS_DERIVED_KEYS) == 0
            || secret_len as usize != suite.hash_len()
            || key_len as usize != suite.key_len()
        {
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
            secret_len,
            key_len,
            keys_derived: true,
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

/// Errors returned by [`Tls13RecordLayer`] and [`TlsConnTable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordLayerError {
    /// Connection was reset (e.g. restored from a durable snapshot or frozen mid-handshake).
    ConnectionReset,
    /// Connection was cleanly closed via `close_notify`.
    ConnectionClosed,
    /// Blue-green standby connection has not been committed via `commit_standby()` yet (Hazard S:D11.1).
    StandbyNotCommitted,
    /// Unknown or removed [`TlsConnId`] in [`TlsConnTable`].
    UnknownConnection(TlsConnId),
    /// AEAD authentication failed (`bad_record_mac`).
    BadRecordMac,
    /// Malformed TLS record framing or inner plaintext.
    DecodeError(&'static str),
    /// Record exceeded RFC 8446 size limits.
    RecordOverflow,
    /// Sequence number space exhausted (`u64::MAX`).
    SequenceExhausted,
    /// Peer sent a fatal TLS alert `(level, description)`.
    PeerAlert { level: u8, description: u8 },
    /// Corrupt, truncated, or version-mismatched snapshot row.
    CorruptSnapshot,
    /// Underlying `ring` cryptographic error.
    Crypto(CryptoError),
}

impl fmt::Display for RecordLayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConnectionReset => write!(f, "TLS 1.3 connection reset"),
            Self::ConnectionClosed => write!(f, "TLS 1.3 connection closed"),
            Self::StandbyNotCommitted => {
                write!(f, "blue-green standby TLS connection not committed yet")
            }
            Self::UnknownConnection(id) => write!(f, "unknown TLS connection id {}", id.0),
            Self::BadRecordMac => write!(f, "TLS 1.3 bad record MAC"),
            Self::DecodeError(msg) => write!(f, "TLS 1.3 decode error: {msg}"),
            Self::RecordOverflow => write!(f, "TLS 1.3 record overflow"),
            Self::SequenceExhausted => write!(f, "TLS 1.3 sequence number exhausted"),
            Self::PeerAlert { level, description } => {
                write!(
                    f,
                    "TLS peer alert (level={level}, description={description})"
                )
            }
            Self::CorruptSnapshot => write!(f, "corrupt TLS 1.3 snapshot row"),
            Self::Crypto(err) => write!(f, "TLS crypto error: {err}"),
        }
    }
}

impl std::error::Error for RecordLayerError {}

/// Outcome of processing a single decrypted TLS 1.3 record from the peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecryptedRecord {
    /// Application data plaintext bytes for the guest socket.
    ApplicationData(Vec<u8>),
    /// Peer sent `KeyUpdate(UpdateNotRequested)`: RX traffic key has been ratcheted.
    KeyUpdatedRxOnly,
    /// Peer sent `KeyUpdate(UpdateRequested)`: RX traffic key has been ratcheted, AND
    /// `response_record` (encrypted under the old TX key) MUST be written to the wire;
    /// our TX traffic key has already been ratcheted for all subsequent writes.
    KeyUpdatedRxAndTx { response_record: Vec<u8> },
    /// Peer sent `close_notify` alert.
    CloseNotify,
    /// Middlebox compatibility dummy `ChangeCipherSpec` record (ignored).
    IgnoredCcs,
}

/// Computes RFC 8446 §5.3 per-record AEAD nonce: `iv XOR (0u32 || seq_be)`.
#[inline]
pub fn compute_tls13_nonce(iv: &[u8; 12], seq: u64) -> [u8; 12] {
    let mut nonce = *iv;
    let seq_bytes = seq.to_be_bytes();
    for i in 0..8 {
        nonce[4 + i] ^= seq_bytes[i];
    }
    nonce
}

/// Non-snapshotted host side-table entry holding lazily expanded `ring` AEAD key schedules.
#[derive(Default, Debug)]
struct AeadSideEntry {
    rx: Option<AeadCipher>,
    tx: Option<AeadCipher>,
}

impl AeadSideEntry {
    fn is_expanded(&self) -> bool {
        self.rx.is_some() || self.tx.is_some()
    }

    fn expand_both(&mut self, state: &mut SerializableTls13State) -> Result<(), RecordLayerError> {
        if state.status != TlsConnStatus::Active as u8 {
            return Ok(());
        }
        let suite = state.ensure_keys_derived()?;
        let klen = suite.key_len();
        if self.rx.is_none() {
            self.rx = Some(
                AeadCipher::new(suite, &state.rx_key[..klen]).map_err(RecordLayerError::Crypto)?,
            );
        }
        if self.tx.is_none() {
            self.tx = Some(
                AeadCipher::new(suite, &state.tx_key[..klen]).map_err(RecordLayerError::Crypto)?,
            );
        }
        Ok(())
    }

    fn ensure_tx(
        &mut self,
        state: &mut SerializableTls13State,
    ) -> Result<&AeadCipher, RecordLayerError> {
        if self.tx.is_none() {
            let suite = state.ensure_keys_derived()?;
            let klen = suite.key_len();
            self.tx = Some(
                AeadCipher::new(suite, &state.tx_key[..klen]).map_err(RecordLayerError::Crypto)?,
            );
        }
        Ok(self.tx.as_ref().expect("tx cipher initialized"))
    }

    fn ensure_rx(
        &mut self,
        state: &mut SerializableTls13State,
    ) -> Result<&AeadCipher, RecordLayerError> {
        if self.rx.is_none() {
            let suite = state.ensure_keys_derived()?;
            let klen = suite.key_len();
            self.rx = Some(
                AeadCipher::new(suite, &state.rx_key[..klen]).map_err(RecordLayerError::Crypto)?,
            );
        }
        Ok(self.rx.as_ref().expect("rx cipher initialized"))
    }
}

fn ensure_active_and_committed(
    state: &SerializableTls13State,
    standby: bool,
) -> Result<(), RecordLayerError> {
    if standby {
        return Err(RecordLayerError::StandbyNotCommitted);
    }
    match TlsConnStatus::from_u8(state.status) {
        Some(TlsConnStatus::Active) => Ok(()),
        Some(TlsConnStatus::Reset) | None => Err(RecordLayerError::ConnectionReset),
        Some(TlsConnStatus::Closed) => Err(RecordLayerError::ConnectionClosed),
    }
}

fn encrypt_record_core(
    state: &mut SerializableTls13State,
    ciphers: &mut AeadSideEntry,
    standby: bool,
    inner_content_type: u8,
    plaintext: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), RecordLayerError> {
    ensure_active_and_committed(state, standby)?;
    if plaintext.len() > MAX_TLS13_PLAINTEXT_LEN {
        return Err(RecordLayerError::RecordOverflow);
    }
    let seq = state.write_seq;
    if seq == u64::MAX {
        return Err(RecordLayerError::SequenceExhausted);
    }
    let tx_cipher = ciphers.ensure_tx(state)?;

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

    let nonce = compute_tls13_nonce(&state.tx_iv, seq);
    let payload_slice = &mut out[start + 5..];
    let tag = tx_cipher
        .seal_in_place_detached(&nonce, &header, payload_slice)
        .map_err(RecordLayerError::Crypto)?;
    out.extend_from_slice(&tag);

    state.write_seq = seq + 1;
    Ok(())
}

fn ratchet_tx_core(
    state: &mut SerializableTls13State,
    ciphers: &mut AeadSideEntry,
) -> Result<(), RecordLayerError> {
    let suite = state.ensure_keys_derived()?;
    let cur = SecretBuf::from_slice(&state.server_app_traffic_secret[..state.secret_len as usize]);
    let next = ratchet_traffic_secret(suite, &cur);
    let (tx_key, klen, tx_iv) = derive_traffic_key_and_iv(suite, next.as_slice());
    state.server_app_traffic_secret = next.bytes;
    state.tx_key = tx_key;
    state.tx_iv = tx_iv;
    state.write_seq = 0;
    state.key_update_generation = state.key_update_generation.wrapping_add(1);
    ciphers.tx =
        Some(AeadCipher::new(suite, &tx_key[..klen as usize]).map_err(RecordLayerError::Crypto)?);
    Ok(())
}

fn ratchet_rx_core(
    state: &mut SerializableTls13State,
    ciphers: &mut AeadSideEntry,
) -> Result<(), RecordLayerError> {
    let suite = state.ensure_keys_derived()?;
    let cur = SecretBuf::from_slice(&state.client_app_traffic_secret[..state.secret_len as usize]);
    let next = ratchet_traffic_secret(suite, &cur);
    let (rx_key, klen, rx_iv) = derive_traffic_key_and_iv(suite, next.as_slice());
    state.client_app_traffic_secret = next.bytes;
    state.rx_key = rx_key;
    state.rx_iv = rx_iv;
    state.read_seq = 0;
    state.key_update_generation = state.key_update_generation.wrapping_add(1);
    ciphers.rx =
        Some(AeadCipher::new(suite, &rx_key[..klen as usize]).map_err(RecordLayerError::Crypto)?);
    Ok(())
}

fn initiate_key_update_core(
    state: &mut SerializableTls13State,
    ciphers: &mut AeadSideEntry,
    standby: bool,
    request: KeyUpdateRequest,
) -> Result<Vec<u8>, RecordLayerError> {
    ensure_active_and_committed(state, standby)?;
    let msg = [HANDSHAKE_TYPE_KEY_UPDATE, 0, 0, 1, request as u8];
    let mut record = Vec::with_capacity(32);
    encrypt_record_core(
        state,
        ciphers,
        standby,
        CONTENT_TYPE_HANDSHAKE,
        &msg,
        &mut record,
    )?;
    ratchet_tx_core(state, ciphers)?;
    Ok(record)
}

fn try_decrypt_next_core(
    state: &mut SerializableTls13State,
    ciphers: &mut AeadSideEntry,
    rx_deframer: &mut Vec<u8>,
    standby: bool,
) -> Result<Option<DecryptedRecord>, RecordLayerError> {
    ensure_active_and_committed(state, standby)?;
    if rx_deframer.len() < 5 {
        return Ok(None);
    }
    let header: [u8; 5] = rx_deframer[..5].try_into().unwrap();
    let outer_type = header[0];
    let payload_len = u16::from_be_bytes([header[3], header[4]]) as usize;
    if payload_len > MAX_TLS13_CIPHERTEXT_LEN {
        return Err(RecordLayerError::RecordOverflow);
    }
    let total_len = 5 + payload_len;
    if rx_deframer.len() < total_len {
        return Ok(None);
    }

    let mut record_bytes: Vec<u8> = rx_deframer.drain(..total_len).collect();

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

    let seq = state.read_seq;
    if seq == u64::MAX {
        return Err(RecordLayerError::SequenceExhausted);
    }
    let rx_cipher = ciphers.ensure_rx(state)?;
    let nonce = compute_tls13_nonce(&state.rx_iv, seq);

    let pt_len = rx_cipher
        .open_in_place_combined(&nonce, &header, &mut record_bytes[5..])
        .map_err(|_| RecordLayerError::BadRecordMac)?;
    state.read_seq = seq + 1;

    // RFC 8446 §5.4: strip trailing zero padding to locate the inner ContentType byte.
    let inner = &record_bytes[5..5 + pt_len];
    let Some(ct_pos) = inner.iter().rposition(|&b| b != 0) else {
        return Err(RecordLayerError::DecodeError(
            "TLSInnerPlaintext contained only zeros",
        ));
    };
    let inner_type = inner[ct_pos];
    let content = &inner[..ct_pos];
    if content.len() > MAX_TLS13_PLAINTEXT_LEN {
        return Err(RecordLayerError::RecordOverflow);
    }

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
                state.status = TlsConnStatus::Closed as u8;
                Ok(Some(DecryptedRecord::CloseNotify))
            } else {
                state.status = TlsConnStatus::Reset as u8;
                Err(RecordLayerError::PeerAlert { level, description })
            }
        }
        CONTENT_TYPE_HANDSHAKE => {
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

            ratchet_rx_core(state, ciphers)?;
            match req {
                KeyUpdateRequest::UpdateNotRequested => Ok(Some(DecryptedRecord::KeyUpdatedRxOnly)),
                KeyUpdateRequest::UpdateRequested => {
                    let response_record = initiate_key_update_core(
                        state,
                        ciphers,
                        standby,
                        KeyUpdateRequest::UpdateNotRequested,
                    )?;
                    Ok(Some(DecryptedRecord::KeyUpdatedRxAndTx { response_record }))
                }
            }
        }
        _ => Err(RecordLayerError::DecodeError(
            "unexpected inner content type",
        )),
    }
}

/// Live TLS 1.3 record layer backed by plain-data [`SerializableTls13State`] and lazily
/// initialized `ring` AEAD key schedules.
pub struct Tls13RecordLayer {
    state: SerializableTls13State,
    suite: Option<Tls13CipherSuite>,
    ciphers: AeadSideEntry,
    standby: bool,
    rx_deframer: Vec<u8>,
}

impl fmt::Debug for Tls13RecordLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tls13RecordLayer")
            .field("state", &self.state)
            .field("suite", &self.suite)
            .field("standby", &self.standby)
            .field("rx_cipher_expanded", &self.ciphers.rx.is_some())
            .field("tx_cipher_expanded", &self.ciphers.tx.is_some())
            .field("rx_deframer_len", &self.rx_deframer.len())
            .finish()
    }
}

impl Tls13RecordLayer {
    /// Restores a committed TLS 1.3 record layer from `state`, eagerly expanding AEAD ciphers
    /// when `status == Active`.
    pub fn from_state(mut state: SerializableTls13State) -> Result<Self, RecordLayerError> {
        let status =
            TlsConnStatus::from_u8(state.status).ok_or(RecordLayerError::CorruptSnapshot)?;
        if status != TlsConnStatus::Active {
            return Ok(Self {
                state,
                suite: None,
                ciphers: AeadSideEntry::default(),
                standby: false,
                rx_deframer: Vec::new(),
            });
        }
        let suite = state.ensure_keys_derived()?;
        let mut ciphers = AeadSideEntry::default();
        ciphers.expand_both(&mut state)?;
        Ok(Self {
            state,
            suite: Some(suite),
            ciphers,
            standby: false,
            rx_deframer: Vec::new(),
        })
    }

    /// Restores a committed TLS 1.3 record layer with **lazy** AEAD key expansion (zero AEAD
    /// expansion until the first RX or TX packet).
    pub fn from_state_lazy(state: SerializableTls13State) -> Result<Self, RecordLayerError> {
        Self::from_state_inner(state, false)
    }

    /// Restores a TLS 1.3 record layer in **blue-green standby mode** (Hazard S:D11.1).
    ///
    /// While in standby, any attempt to encrypt, emit, initiate `KeyUpdate`, or decrypt
    /// returns [`RecordLayerError::StandbyNotCommitted`] without advancing sequence numbers
    /// or expanding AEAD ciphers. Call [`Self::commit_standby`] ONLY after the old warden
    /// has been retired.
    pub fn from_state_standby(state: SerializableTls13State) -> Result<Self, RecordLayerError> {
        Self::from_state_inner(state, true)
    }

    fn from_state_inner(
        state: SerializableTls13State,
        standby: bool,
    ) -> Result<Self, RecordLayerError> {
        let status =
            TlsConnStatus::from_u8(state.status).ok_or(RecordLayerError::CorruptSnapshot)?;
        let suite = if status == TlsConnStatus::Active {
            Some(
                Tls13CipherSuite::from_wire_id(state.cipher_suite)
                    .ok_or(RecordLayerError::CorruptSnapshot)?,
            )
        } else {
            None
        };
        Ok(Self {
            state,
            suite,
            ciphers: AeadSideEntry::default(),
            standby,
            rx_deframer: Vec::new(),
        })
    }

    /// Returns `true` if this connection is currently guarded in blue-green standby mode.
    pub fn is_standby(&self) -> bool {
        self.standby
    }

    /// Commits a blue-green standby connection, enabling record I/O (Hazard S:D11.1).
    pub fn commit_standby(&mut self) {
        self.standby = false;
    }

    /// Returns `true` if either RX or TX AEAD key schedule has been expanded.
    pub fn is_aead_expanded(&self) -> bool {
        self.ciphers.is_expanded()
    }

    /// Exports the plain-data snapshot state according to `kind`.
    pub fn snapshot(&self, kind: SnapshotKind) -> SerializableTls13State {
        self.state.for_snapshot(kind)
    }

    /// Current connection status.
    pub fn status(&self) -> TlsConnStatus {
        TlsConnStatus::from_u8(self.state.status).unwrap_or(TlsConnStatus::Reset)
    }

    /// Current RX sequence number.
    pub fn read_seq(&self) -> u64 {
        self.state.read_seq
    }

    /// Current TX sequence number.
    pub fn write_seq(&self) -> u64 {
        self.state.write_seq
    }

    /// Number of RX/TX `KeyUpdate` ratchets performed so far.
    pub fn key_update_generation(&self) -> u16 {
        self.state.key_update_generation
    }

    /// Negotiated cipher suite (if `Active`).
    pub fn cipher_suite(&self) -> Option<Tls13CipherSuite> {
        self.suite
    }

    /// Returns `true` when TX sequence count has reached the suite's confidentiality limit
    /// and a proactive [`Self::initiate_key_update`] should be sent.
    pub fn needs_tx_key_update(&self) -> bool {
        self.suite
            .is_some_and(|s| self.state.write_seq >= s.confidentiality_limit())
    }

    /// Takes any unconsumed raw ciphertext bytes currently buffered in the RX deframer.
    pub fn take_buffered_rx_ciphertext(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.rx_deframer)
    }

    /// Appends raw incoming ciphertext bytes into the RX deframer (permitted even in standby
    /// to stage leftover bytes from a transient transfer).
    pub fn push_rx_ciphertext(&mut self, bytes: &[u8]) {
        self.rx_deframer.extend_from_slice(bytes);
    }

    /// Encrypts a single TLS 1.3 record with `inner_content_type` and appends the wire record into `out`.
    pub fn encrypt_record_into(
        &mut self,
        inner_content_type: u8,
        plaintext: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), RecordLayerError> {
        encrypt_record_core(
            &mut self.state,
            &mut self.ciphers,
            self.standby,
            inner_content_type,
            plaintext,
            out,
        )
    }

    /// Encrypts arbitrary-length application data, chunking into `<= 16 KiB` TLS 1.3 records.
    pub fn encrypt_app_data(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, RecordLayerError> {
        ensure_active_and_committed(&self.state, self.standby)?;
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

    /// Encrypts a `close_notify` alert record and transitions the connection to [`TlsConnStatus::Closed`].
    pub fn encrypt_close_notify(&mut self) -> Result<Vec<u8>, RecordLayerError> {
        let mut out = Vec::with_capacity(32);
        self.encrypt_record_into(CONTENT_TYPE_ALERT, &[1, 0], &mut out)?;
        self.state.status = TlsConnStatus::Closed as u8;
        Ok(out)
    }

    /// Initiates a server-side RFC 8446 §4.6.3 `KeyUpdate`, returning the wire record encrypted
    /// under the old TX key and ratcheting TX traffic secrets (`write_seq = 0`).
    pub fn initiate_key_update(
        &mut self,
        request: KeyUpdateRequest,
    ) -> Result<Vec<u8>, RecordLayerError> {
        initiate_key_update_core(&mut self.state, &mut self.ciphers, self.standby, request)
    }

    /// Attempts to deframe and decrypt the next complete TLS 1.3 record from the RX deframer.
    pub fn try_decrypt_next(&mut self) -> Result<Option<DecryptedRecord>, RecordLayerError> {
        try_decrypt_next_core(
            &mut self.state,
            &mut self.ciphers,
            &mut self.rx_deframer,
            self.standby,
        )
    }

    /// Zero-allocation single-record encrypt helper writing a complete TLS 1.3 ApplicationData
    /// wire record into `out_buf` (which must have length `>= 5 + plaintext.len() + 1 + 16`).
    pub fn encrypt_record_in_place(
        &mut self,
        plaintext: &[u8],
        out_buf: &mut [u8],
    ) -> Result<usize, RecordLayerError> {
        ensure_active_and_committed(&self.state, self.standby)?;
        if plaintext.len() > MAX_TLS13_PLAINTEXT_LEN {
            return Err(RecordLayerError::RecordOverflow);
        }
        let encrypted_len = plaintext.len() + 1 + 16;
        let total = 5 + encrypted_len;
        if out_buf.len() < total {
            return Err(RecordLayerError::RecordOverflow);
        }
        let seq = self.state.write_seq;
        if seq == u64::MAX {
            return Err(RecordLayerError::SequenceExhausted);
        }
        let tx_cipher = self.ciphers.ensure_tx(&mut self.state)?;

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
        let tag = tx_cipher
            .seal_in_place_detached(&nonce, &header, &mut out_buf[5..5 + plaintext.len() + 1])
            .map_err(RecordLayerError::Crypto)?;
        out_buf[5 + plaintext.len() + 1..total].copy_from_slice(&tag);
        self.state.write_seq = seq + 1;
        Ok(total)
    }

    /// Zero-allocation single-record decrypt helper authenticating and decrypting a single
    /// wire ApplicationData record in place, returning plaintext length (excluding inner type byte).
    pub fn decrypt_record_in_place(
        &mut self,
        wire_record: &mut [u8],
    ) -> Result<usize, RecordLayerError> {
        ensure_active_and_committed(&self.state, self.standby)?;
        if wire_record.len() < 5 + 17 {
            return Err(RecordLayerError::DecodeError("record too short"));
        }
        let header: [u8; 5] = wire_record[..5].try_into().unwrap();
        let seq = self.state.read_seq;
        if seq == u64::MAX {
            return Err(RecordLayerError::SequenceExhausted);
        }
        let rx_cipher = self.ciphers.ensure_rx(&mut self.state)?;
        let nonce = compute_tls13_nonce(&self.state.rx_iv, seq);
        let pt_len = rx_cipher
            .open_in_place_combined(&nonce, &header, &mut wire_record[5..])
            .map_err(|_| RecordLayerError::BadRecordMac)?;
        self.state.read_seq = seq + 1;
        if pt_len == 0 {
            return Err(RecordLayerError::DecodeError("empty inner plaintext"));
        }
        Ok(pt_len - 1)
    }
}

// ===========================================================================
// TlsConnTable: table-backed connection store with lazy AEAD side-table expansion
// ===========================================================================

/// Slot identifier for a TLS 1.3 connection stored inside [`TlsConnTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TlsConnId(pub u32);

struct TableRow {
    state: SerializableTls13State,
    standby: bool,
    rx_deframer: Vec<u8>,
}

/// Serialized full-row table snapshot (`216` bytes/conn + optional partial RX ciphertext).
///
/// Wipes all serialized row buffers on [`Drop`].
#[derive(Clone)]
pub struct TlsTableSnapshotFull {
    /// Snapshot kind used to produce this export.
    pub kind: SnapshotKind,
    /// `(conn_id, full_row_216_bytes, leftover_rx_ciphertext)` entries.
    pub entries: Vec<(TlsConnId, [u8; FULL_ROW_BYTES], Vec<u8>)>,
}

impl Drop for TlsTableSnapshotFull {
    fn drop(&mut self) {
        for (_, row, _) in &mut self.entries {
            wipe_bytes(row);
        }
    }
}

impl fmt::Debug for TlsTableSnapshotFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsTableSnapshotFull")
            .field("kind", &self.kind)
            .field("len", &self.entries.len())
            .field("rows", &"[REDACTED]")
            .finish()
    }
}

/// Binary magic header for serialized [`TlsTableSnapshotFull`] payloads (`"RVTF"`).
const TLS_TABLE_FULL_MAGIC: [u8; 4] = *b"RVTF";
/// Binary magic header for serialized [`TlsTableSnapshotCompact`] payloads (`"RVTC"`).
const TLS_TABLE_COMPACT_MAGIC: [u8; 4] = *b"RVTC";
/// Wire format version for serialized TLS table snapshots.
const TLS_TABLE_SNAPSHOT_VERSION: u16 = 1;

fn encode_tls_table_rows<const N: usize>(
    magic: [u8; 4],
    kind: SnapshotKind,
    entries: &[(TlsConnId, [u8; N], Vec<u8>)],
) -> Vec<u8> {
    let total_leftover: usize = entries.iter().map(|(_, _, l)| l.len()).sum();
    let mut out = Vec::with_capacity(11 + entries.len() * (8 + N) + total_leftover);
    out.extend_from_slice(&magic);
    out.extend_from_slice(&TLS_TABLE_SNAPSHOT_VERSION.to_le_bytes());
    out.push(match kind {
        SnapshotKind::Transient => 0,
        SnapshotKind::Durable => 1,
    });
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (id, row, leftover) in entries {
        out.extend_from_slice(&id.0.to_le_bytes());
        out.extend_from_slice(row);
        out.extend_from_slice(&(leftover.len() as u32).to_le_bytes());
        out.extend_from_slice(leftover);
    }
    out
}

/// RAII guard that wipes a temporary fixed-size secret row buffer on drop.
struct WipeRow<const N: usize>([u8; N]);

impl<const N: usize> Drop for WipeRow<N> {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

/// RAII guard that wipes all decoded secret rows if decoding fails before returning.
#[allow(clippy::type_complexity)]
struct WipeRows<const N: usize>(Vec<(TlsConnId, [u8; N], Vec<u8>)>);

impl<const N: usize> WipeRows<N> {
    fn with_capacity(cap: usize) -> Self {
        Self(Vec::with_capacity(cap))
    }

    fn into_inner(mut self) -> Vec<(TlsConnId, [u8; N], Vec<u8>)> {
        core::mem::take(&mut self.0)
    }
}

impl<const N: usize> Drop for WipeRows<N> {
    fn drop(&mut self) {
        for (_, row, _) in &mut self.0 {
            wipe_bytes(row);
        }
    }
}

#[allow(clippy::type_complexity)]
fn decode_tls_table_rows<const N: usize>(
    bytes: &[u8],
    expected_magic: [u8; 4],
) -> Result<(SnapshotKind, Vec<(TlsConnId, [u8; N], Vec<u8>)>), RecordLayerError> {
    if bytes.len() < 11 {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    if bytes[0..4] != expected_magic {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != TLS_TABLE_SNAPSHOT_VERSION {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    let kind = match bytes[6] {
        0 => SnapshotKind::Transient,
        1 => SnapshotKind::Durable,
        _ => return Err(RecordLayerError::CorruptSnapshot),
    };
    let count = u32::from_le_bytes([bytes[7], bytes[8], bytes[9], bytes[10]]) as usize;
    if count > MAX_RESTORE_SLOT_INDEX {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    let mut pos = 11usize;
    let mut entries = WipeRows::<N>::with_capacity(count.min(1024));
    for _ in 0..count {
        let min_entry = 4 + N + 4;
        if bytes.len().saturating_sub(pos) < min_entry {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let id = TlsConnId(u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()));
        pos += 4;
        let mut row = WipeRow([0u8; N]);
        row.0.copy_from_slice(&bytes[pos..pos + N]);
        pos += N;
        let leftover_len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if bytes.len().saturating_sub(pos) < leftover_len {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let leftover = bytes[pos..pos + leftover_len].to_vec();
        pos += leftover_len;
        entries.0.push((id, row.0, leftover));
    }
    if pos != bytes.len() {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    Ok((kind, entries.into_inner()))
}

impl TlsTableSnapshotFull {
    /// Encode this full-row TLS table snapshot into a versioned binary payload.
    pub fn encode(&self) -> Vec<u8> {
        encode_tls_table_rows(TLS_TABLE_FULL_MAGIC, self.kind, &self.entries)
    }

    /// Decode a full-row TLS table snapshot from a versioned binary payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, RecordLayerError> {
        let (kind, entries) = decode_tls_table_rows::<FULL_ROW_BYTES>(bytes, TLS_TABLE_FULL_MAGIC)?;
        Ok(Self { kind, entries })
    }
}

/// Serialized compact-row table snapshot (`120` bytes/conn + optional partial RX ciphertext).
///
/// Wipes all serialized row buffers on [`Drop`].
#[derive(Clone)]
pub struct TlsTableSnapshotCompact {
    /// Snapshot kind used to produce this export.
    pub kind: SnapshotKind,
    /// `(conn_id, compact_row_120_bytes, leftover_rx_ciphertext)` entries.
    pub entries: Vec<(TlsConnId, [u8; COMPACT_ROW_BYTES], Vec<u8>)>,
}

impl Drop for TlsTableSnapshotCompact {
    fn drop(&mut self) {
        for (_, row, _) in &mut self.entries {
            wipe_bytes(row);
        }
    }
}

impl fmt::Debug for TlsTableSnapshotCompact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsTableSnapshotCompact")
            .field("kind", &self.kind)
            .field("len", &self.entries.len())
            .field("rows", &"[REDACTED]")
            .finish()
    }
}

impl TlsTableSnapshotCompact {
    /// Encode this compact-row TLS table snapshot into a versioned binary payload.
    pub fn encode(&self) -> Vec<u8> {
        encode_tls_table_rows(TLS_TABLE_COMPACT_MAGIC, self.kind, &self.entries)
    }

    /// Decode a compact-row TLS table snapshot from a versioned binary payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, RecordLayerError> {
        let (kind, entries) =
            decode_tls_table_rows::<COMPACT_ROW_BYTES>(bytes, TLS_TABLE_COMPACT_MAGIC)?;
        Ok(Self { kind, entries })
    }
}

/// Warden TLS 1.3 connection table separating snapshotted plain-data rows from the
/// non-snapshotted `ring` AEAD key-schedule side table.
///
/// On restore via [`Self::restore_full_lazy`] or [`Self::restore_compact_lazy`], zero AEAD
/// key schedules are expanded up front; each slot populates its side-table entry lazily on
/// its first RX or TX packet, keeping 10,000-connection restore pauses sub-millisecond.
pub struct TlsConnTable {
    rows: Vec<Option<TableRow>>,
    side_table: Vec<Option<AeadSideEntry>>,
    free_list: Vec<u32>,
    active_count: usize,
}

impl Default for TlsConnTable {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for TlsConnTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConnTable")
            .field("len", &self.active_count)
            .field("slots", &self.rows.len())
            .field("expanded_ciphers", &self.expanded_cipher_count())
            .finish()
    }
}

impl TlsConnTable {
    /// Creates an empty connection table.
    pub fn new() -> Self {
        Self {
            rows: Vec::new(),
            side_table: Vec::new(),
            free_list: Vec::new(),
            active_count: 0,
        }
    }

    /// Creates an empty connection table pre-sized for `capacity` connections.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            rows: Vec::with_capacity(capacity),
            side_table: Vec::with_capacity(capacity),
            free_list: Vec::new(),
            active_count: 0,
        }
    }

    /// Number of occupied connection slots in the table.
    pub fn len(&self) -> usize {
        self.active_count
    }

    /// Returns `true` if no connections are stored.
    pub fn is_empty(&self) -> bool {
        self.active_count == 0
    }

    /// Number of connections whose non-snapshotted AEAD side-table entry is currently expanded.
    pub fn expanded_cipher_count(&self) -> usize {
        self.side_table
            .iter()
            .filter(|e| e.as_ref().is_some_and(AeadSideEntry::is_expanded))
            .count()
    }

    /// Inserts an existing [`Tls13RecordLayer`] (moving its plain-data state, standby flag,
    /// leftover RX buffer, and any already-expanded AEAD ciphers into the table).
    pub fn insert_record_layer(&mut self, layer: Tls13RecordLayer) -> TlsConnId {
        let row = TableRow {
            state: layer.state,
            standby: layer.standby,
            rx_deframer: layer.rx_deframer,
        };
        let side = if layer.ciphers.is_expanded() {
            Some(layer.ciphers)
        } else {
            None
        };
        self.insert_slot(row, side)
    }

    /// Inserts a plain-data [`SerializableTls13State`] with lazy AEAD side-table initialization.
    pub fn insert_state(
        &mut self,
        state: SerializableTls13State,
        standby: bool,
    ) -> Result<TlsConnId, RecordLayerError> {
        let status =
            TlsConnStatus::from_u8(state.status).ok_or(RecordLayerError::CorruptSnapshot)?;
        if status == TlsConnStatus::Active
            && Tls13CipherSuite::from_wire_id(state.cipher_suite).is_none()
        {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let row = TableRow {
            state,
            standby,
            rx_deframer: Vec::new(),
        };
        Ok(self.insert_slot(row, None))
    }

    fn insert_slot(&mut self, row: TableRow, side: Option<AeadSideEntry>) -> TlsConnId {
        self.active_count += 1;
        if let Some(slot) = self.free_list.pop() {
            let idx = slot as usize;
            self.rows[idx] = Some(row);
            self.side_table[idx] = side;
            TlsConnId(slot)
        } else {
            let slot = self.rows.len() as u32;
            self.rows.push(Some(row));
            self.side_table.push(side);
            TlsConnId(slot)
        }
    }

    /// Removes a connection and drops its AEAD side-table entry.
    pub fn remove(&mut self, id: TlsConnId) -> Option<SerializableTls13State> {
        let idx = id.0 as usize;
        let row = self.rows.get_mut(idx)?.take()?;
        self.side_table[idx] = None;
        self.free_list.push(id.0);
        self.active_count -= 1;
        Some(row.state)
    }

    /// Returns an immutable view of the plain-data state for `id`.
    pub fn get_state(&self, id: TlsConnId) -> Option<&SerializableTls13State> {
        self.rows
            .get(id.0 as usize)
            .and_then(|r| r.as_ref())
            .map(|r| &r.state)
    }

    /// Returns whether `id` is currently in blue-green standby mode.
    pub fn is_standby(&self, id: TlsConnId) -> Option<bool> {
        self.rows
            .get(id.0 as usize)
            .and_then(|r| r.as_ref())
            .map(|r| r.standby)
    }

    /// Commits a single blue-green standby connection (Hazard S:D11.1).
    pub fn commit_standby(&mut self, id: TlsConnId) -> Result<(), RecordLayerError> {
        let row = self
            .rows
            .get_mut(id.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(RecordLayerError::UnknownConnection(id))?;
        row.standby = false;
        Ok(())
    }

    /// Commits all blue-green standby connections in the table (called once the old warden is retired).
    pub fn commit_standby_all(&mut self) {
        for row in self.rows.iter_mut().flatten() {
            row.standby = false;
        }
    }

    /// Appends raw incoming ciphertext bytes to connection `id`'s RX deframer.
    pub fn push_rx_ciphertext(
        &mut self,
        id: TlsConnId,
        data: &[u8],
    ) -> Result<(), RecordLayerError> {
        let row = self
            .rows
            .get_mut(id.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(RecordLayerError::UnknownConnection(id))?;
        row.rx_deframer.extend_from_slice(data);
        Ok(())
    }

    /// Drains any unconsumed partial RX ciphertext buffered for connection `id`.
    pub fn take_buffered_rx_ciphertext(
        &mut self,
        id: TlsConnId,
    ) -> Result<Vec<u8>, RecordLayerError> {
        let row = self
            .rows
            .get_mut(id.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(RecordLayerError::UnknownConnection(id))?;
        Ok(core::mem::take(&mut row.rx_deframer))
    }

    fn slot_mut(
        &mut self,
        id: TlsConnId,
    ) -> Result<(&mut TableRow, &mut AeadSideEntry), RecordLayerError> {
        let idx = id.0 as usize;
        let row = self
            .rows
            .get_mut(idx)
            .and_then(Option::as_mut)
            .ok_or(RecordLayerError::UnknownConnection(id))?;
        let side = self.side_table[idx].get_or_insert_with(AeadSideEntry::default);
        Ok((row, side))
    }

    /// Encrypts application data for connection `id`, lazily expanding TX AEAD cipher if needed.
    pub fn encrypt_app_data(
        &mut self,
        id: TlsConnId,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, RecordLayerError> {
        let (row, side) = self.slot_mut(id)?;
        ensure_active_and_committed(&row.state, row.standby)?;
        let mut out = Vec::with_capacity(plaintext.len() + 32);
        if plaintext.is_empty() {
            encrypt_record_core(
                &mut row.state,
                side,
                row.standby,
                CONTENT_TYPE_APPLICATION_DATA,
                &[],
                &mut out,
            )?;
            return Ok(out);
        }
        for chunk in plaintext.chunks(MAX_TLS13_PLAINTEXT_LEN) {
            encrypt_record_core(
                &mut row.state,
                side,
                row.standby,
                CONTENT_TYPE_APPLICATION_DATA,
                chunk,
                &mut out,
            )?;
        }
        Ok(out)
    }

    /// Encrypts a `close_notify` alert for connection `id` and marks it `Closed`.
    pub fn encrypt_close_notify(&mut self, id: TlsConnId) -> Result<Vec<u8>, RecordLayerError> {
        let (row, side) = self.slot_mut(id)?;
        let mut out = Vec::with_capacity(32);
        encrypt_record_core(
            &mut row.state,
            side,
            row.standby,
            CONTENT_TYPE_ALERT,
            &[1, 0],
            &mut out,
        )?;
        row.state.status = TlsConnStatus::Closed as u8;
        Ok(out)
    }

    /// Initiates an RFC 8446 §4.6.3 `KeyUpdate` for connection `id`.
    pub fn initiate_key_update(
        &mut self,
        id: TlsConnId,
        request: KeyUpdateRequest,
    ) -> Result<Vec<u8>, RecordLayerError> {
        let (row, side) = self.slot_mut(id)?;
        initiate_key_update_core(&mut row.state, side, row.standby, request)
    }

    /// Deframes and decrypts the next TLS 1.3 record for connection `id`, lazily expanding
    /// RX AEAD cipher if needed.
    pub fn try_decrypt_next(
        &mut self,
        id: TlsConnId,
    ) -> Result<Option<DecryptedRecord>, RecordLayerError> {
        let (row, side) = self.slot_mut(id)?;
        try_decrypt_next_core(&mut row.state, side, &mut row.rx_deframer, row.standby)
    }

    /// Exports all connections as full 216-byte rows according to `kind`.
    ///
    /// For [`SnapshotKind::Durable`], every row is stripped/zeroed to `Reset` and leftover
    /// ciphertext is discarded.
    pub fn snapshot_full(&self, kind: SnapshotKind) -> TlsTableSnapshotFull {
        let mut entries = Vec::with_capacity(self.active_count);
        for (idx, row_opt) in self.rows.iter().enumerate() {
            let Some(row) = row_opt else {
                continue;
            };
            let encoded = row.state.encode_full(kind);
            let leftover = match kind {
                SnapshotKind::Transient => row.rx_deframer.clone(),
                SnapshotKind::Durable => Vec::new(),
            };
            entries.push((TlsConnId(idx as u32), encoded, leftover));
        }
        TlsTableSnapshotFull { kind, entries }
    }

    /// Exports all connections as compact 120-byte rows according to `kind`.
    pub fn snapshot_compact(&self, kind: SnapshotKind) -> TlsTableSnapshotCompact {
        let mut entries = Vec::with_capacity(self.active_count);
        for (idx, row_opt) in self.rows.iter().enumerate() {
            let Some(row) = row_opt else {
                continue;
            };
            let encoded = row.state.encode_compact(kind);
            let leftover = match kind {
                SnapshotKind::Transient => row.rx_deframer.clone(),
                SnapshotKind::Durable => Vec::new(),
            };
            entries.push((TlsConnId(idx as u32), encoded, leftover));
        }
        TlsTableSnapshotCompact { kind, entries }
    }

    /// Restores a table from a full 216-byte snapshot with **lazy** AEAD side-table expansion.
    ///
    /// Zero AEAD ciphers are expanded during restore; `expanded_cipher_count()` is `0` until
    /// packets arrive.
    pub fn restore_full_lazy(
        snap: &TlsTableSnapshotFull,
        standby: bool,
    ) -> Result<Self, RecordLayerError> {
        Self::restore_full_inner(snap, standby, false)
    }

    /// Restores a table from a full 216-byte snapshot, **eagerly** expanding all AEAD ciphers.
    pub fn restore_full_eager(
        snap: &TlsTableSnapshotFull,
        standby: bool,
    ) -> Result<Self, RecordLayerError> {
        Self::restore_full_inner(snap, standby, true)
    }

    fn restore_full_inner(
        snap: &TlsTableSnapshotFull,
        standby: bool,
        eager_aead: bool,
    ) -> Result<Self, RecordLayerError> {
        let slot_count = compute_slot_count(snap.entries.iter().map(|(id, _, _)| *id))?;
        let mut rows: Vec<Option<TableRow>> = (0..slot_count).map(|_| None).collect();
        let mut side_table: Vec<Option<AeadSideEntry>> = (0..slot_count).map(|_| None).collect();
        let mut active_count = 0usize;

        for (id, encoded, leftover) in &snap.entries {
            let idx = id.0 as usize;
            if rows[idx].is_some() {
                return Err(RecordLayerError::CorruptSnapshot);
            }
            let mut state = SerializableTls13State::decode_full(encoded)?;
            let side = if eager_aead && state.status == TlsConnStatus::Active as u8 {
                let mut entry = AeadSideEntry::default();
                entry.expand_both(&mut state)?;
                Some(entry)
            } else {
                None
            };
            rows[idx] = Some(TableRow {
                state,
                standby,
                rx_deframer: leftover.clone(),
            });
            side_table[idx] = side;
            active_count += 1;
        }

        let free_list = build_free_list(&rows);
        Ok(Self {
            rows,
            side_table,
            free_list,
            active_count,
        })
    }

    /// Restores a table from a compact 120-byte snapshot with **lazy** HKDF + AEAD expansion.
    ///
    /// Both HKDF `(key, iv)` derivation and `ring` AEAD key expansion are deferred until each
    /// connection's first RX or TX packet.
    pub fn restore_compact_lazy(
        snap: &TlsTableSnapshotCompact,
        standby: bool,
    ) -> Result<Self, RecordLayerError> {
        Self::restore_compact_inner(snap, standby, false)
    }

    /// Restores a table from a compact 120-byte snapshot, **eagerly** running HKDF and
    /// expanding all `ring` AEAD ciphers.
    pub fn restore_compact_eager(
        snap: &TlsTableSnapshotCompact,
        standby: bool,
    ) -> Result<Self, RecordLayerError> {
        Self::restore_compact_inner(snap, standby, true)
    }

    fn restore_compact_inner(
        snap: &TlsTableSnapshotCompact,
        standby: bool,
        eager_aead: bool,
    ) -> Result<Self, RecordLayerError> {
        let slot_count = compute_slot_count(snap.entries.iter().map(|(id, _, _)| *id))?;
        let mut rows: Vec<Option<TableRow>> = (0..slot_count).map(|_| None).collect();
        let mut side_table: Vec<Option<AeadSideEntry>> = (0..slot_count).map(|_| None).collect();
        let mut active_count = 0usize;

        for (id, encoded, leftover) in &snap.entries {
            let idx = id.0 as usize;
            if rows[idx].is_some() {
                return Err(RecordLayerError::CorruptSnapshot);
            }
            let mut state = if eager_aead {
                SerializableTls13State::decode_compact(encoded)?
            } else {
                SerializableTls13State::decode_compact_deferred(encoded)?
            };
            let side = if eager_aead && state.status == TlsConnStatus::Active as u8 {
                let mut entry = AeadSideEntry::default();
                entry.expand_both(&mut state)?;
                Some(entry)
            } else {
                None
            };
            rows[idx] = Some(TableRow {
                state,
                standby,
                rx_deframer: leftover.clone(),
            });
            side_table[idx] = side;
            active_count += 1;
        }

        let free_list = build_free_list(&rows);
        Ok(Self {
            rows,
            side_table,
            free_list,
            active_count,
        })
    }
}

fn compute_slot_count(ids: impl Iterator<Item = TlsConnId>) -> Result<usize, RecordLayerError> {
    let mut max_plus_one = 0usize;
    for id in ids {
        let idx = id.0 as usize;
        if idx >= MAX_RESTORE_SLOT_INDEX {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        max_plus_one = max_plus_one.max(idx + 1);
    }
    Ok(max_plus_one)
}

fn build_free_list(rows: &[Option<TableRow>]) -> Vec<u32> {
    let mut free = Vec::new();
    for (idx, r) in rows.iter().enumerate() {
        if r.is_none() {
            free.push(idx as u32);
        }
    }
    free
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_codec_round_trip_and_redacted_debug() {
        let suite = Tls13CipherSuite::Aes256GcmSha384;
        let csec = SecretBuf::from_slice(&[0xAB; 48]);
        let ssec = SecretBuf::from_slice(&[0xCD; 48]);
        let mut st = SerializableTls13State::from_traffic_secrets(suite, &csec, &ssec, 17, 42);
        st.key_update_generation = 3;

        let dbg = format!("{st:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("abab"));
        assert!(!dbg.contains("cdcd"));

        let compact = st.encode_compact(SnapshotKind::Transient);
        assert_eq!(compact.len(), COMPACT_ROW_BYTES);
        let dec_c = SerializableTls13State::decode_compact(&compact).unwrap();
        assert_eq!(dec_c.read_seq, 17);
        assert_eq!(dec_c.write_seq, 42);
        assert_eq!(dec_c.key_update_generation, 3);
        assert_eq!(dec_c.rx_key, st.rx_key);
        assert_eq!(dec_c.tx_iv, st.tx_iv);

        let full = st.encode_full(SnapshotKind::Transient);
        assert_eq!(full.len(), FULL_ROW_BYTES);
        let dec_f = SerializableTls13State::decode_full(&full).unwrap();
        assert_eq!(dec_f.rx_key, st.rx_key);
        assert_eq!(dec_f.tx_key, st.tx_key);
        assert_eq!(dec_f.read_seq, 17);
        assert_eq!(dec_f.write_seq, 42);

        // Durable encoding zeroes secrets and marks Reset.
        let dur_f = st.encode_full(SnapshotKind::Durable);
        assert_eq!(dur_f[1], TlsConnStatus::Reset as u8);
        assert!(dur_f[2..].iter().all(|&b| b == 0));

        let dur_c = st.encode_compact(SnapshotKind::Durable);
        assert_eq!(dur_c[1], TlsConnStatus::Reset as u8);
        assert!(dur_c[2..].iter().all(|&b| b == 0));
    }

    #[test]
    fn standby_guard_blocks_io_until_commit() {
        let suite = Tls13CipherSuite::Aes128GcmSha256;
        let sec = SecretBuf::from_slice(&[0x55; 32]);
        let st = SerializableTls13State::from_traffic_secrets(suite, &sec, &sec, 5, 9);

        let mut layer = Tls13RecordLayer::from_state_standby(st).unwrap();
        assert!(layer.is_standby());
        assert!(!layer.is_aead_expanded());
        assert_eq!(
            layer.encrypt_app_data(b"forbidden"),
            Err(RecordLayerError::StandbyNotCommitted)
        );
        assert_eq!(
            layer.initiate_key_update(KeyUpdateRequest::UpdateNotRequested),
            Err(RecordLayerError::StandbyNotCommitted)
        );
        assert_eq!(
            layer.try_decrypt_next(),
            Err(RecordLayerError::StandbyNotCommitted)
        );
        assert_eq!(layer.write_seq(), 9);
        assert_eq!(layer.read_seq(), 5);
        assert!(!layer.is_aead_expanded());

        layer.commit_standby();
        assert!(!layer.is_standby());
        let wire = layer.encrypt_app_data(b"allowed-after-commit").unwrap();
        assert!(layer.is_aead_expanded());
        assert_eq!(layer.write_seq(), 10);
        assert!(!wire.is_empty());
    }

    #[test]
    fn conn_table_lazy_restore_expands_only_on_first_packet() {
        let suite = Tls13CipherSuite::Aes128GcmSha256;
        let mut table = TlsConnTable::with_capacity(8);
        let mut ids = Vec::new();
        for i in 0..8u8 {
            let sec = SecretBuf::from_slice(&[i + 1; 32]);
            let st = SerializableTls13State::from_traffic_secrets(suite, &sec, &sec, 0, 0);
            ids.push(table.insert_state(st, false).unwrap());
        }

        let snap = table.snapshot_full(SnapshotKind::Transient);
        let mut restored = TlsConnTable::restore_full_lazy(&snap, true).unwrap();
        assert_eq!(restored.len(), 8);
        assert_eq!(restored.expanded_cipher_count(), 0);
        assert_eq!(
            restored.encrypt_app_data(ids[0], b"nope"),
            Err(RecordLayerError::StandbyNotCommitted)
        );
        assert_eq!(restored.expanded_cipher_count(), 0);

        restored.commit_standby_all();
        let wire = restored.encrypt_app_data(ids[3], b"hello").unwrap();
        assert_eq!(restored.expanded_cipher_count(), 1);
        restored.push_rx_ciphertext(ids[3], &wire).unwrap();
        assert_eq!(
            restored.try_decrypt_next(ids[3]).unwrap(),
            Some(DecryptedRecord::ApplicationData(b"hello".to_vec()))
        );
        assert_eq!(restored.expanded_cipher_count(), 1);
    }

    fn build_two_conn_tls_table() -> (TlsConnTable, [TlsConnId; 2]) {
        let suite = Tls13CipherSuite::Aes128GcmSha256;
        let mut table = TlsConnTable::with_capacity(4);
        let s0 = SerializableTls13State::from_traffic_secrets(
            suite,
            &SecretBuf::from_slice(&[0x11; 32]),
            &SecretBuf::from_slice(&[0x22; 32]),
            3,
            7,
        );
        let s1 = SerializableTls13State::from_traffic_secrets(
            suite,
            &SecretBuf::from_slice(&[0x33; 32]),
            &SecretBuf::from_slice(&[0x44; 32]),
            11,
            19,
        );
        let id0 = table.insert_state(s0, false).unwrap();
        let id1 = table.insert_state(s1, false).unwrap();
        // Push a partial TLS record header as leftover RX ciphertext on id1.
        table.push_rx_ciphertext(id1, &[0x17, 0x03, 0x03]).unwrap();
        (table, [id0, id1])
    }

    #[test]
    fn tls_table_snapshot_full_and_compact_round_trip() {
        let (table, ids) = build_two_conn_tls_table();

        // Full ("RVTF") round-trip.
        let full = table.snapshot_full(SnapshotKind::Transient);
        let full_bytes = full.encode();
        assert_eq!(&full_bytes[0..4], &TLS_TABLE_FULL_MAGIC);
        let full_dec = TlsTableSnapshotFull::decode(&full_bytes).unwrap();
        assert_eq!(full_dec.kind, SnapshotKind::Transient);
        assert_eq!(full_dec.entries.len(), 2);
        assert_eq!(full_dec.entries[1].2, vec![0x17, 0x03, 0x03]);
        let restored_full = TlsConnTable::restore_full_lazy(&full_dec, false).unwrap();
        assert_eq!(restored_full.len(), 2);
        assert_eq!(restored_full.get_state(ids[0]).unwrap().write_seq, 7);
        assert_eq!(restored_full.get_state(ids[1]).unwrap().read_seq, 11);

        // Compact ("RVTC") round-trip.
        let compact = table.snapshot_compact(SnapshotKind::Transient);
        let compact_bytes = compact.encode();
        assert_eq!(&compact_bytes[0..4], &TLS_TABLE_COMPACT_MAGIC);
        let compact_dec = TlsTableSnapshotCompact::decode(&compact_bytes).unwrap();
        assert_eq!(compact_dec.kind, SnapshotKind::Transient);
        assert_eq!(compact_dec.entries.len(), 2);
        assert_eq!(compact_dec.entries[1].2, vec![0x17, 0x03, 0x03]);
        let restored_compact = TlsConnTable::restore_compact_lazy(&compact_dec, false).unwrap();
        assert_eq!(restored_compact.len(), 2);
        assert_eq!(restored_compact.get_state(ids[0]).unwrap().write_seq, 7);
        assert_eq!(restored_compact.get_state(ids[1]).unwrap().read_seq, 11);
    }

    fn assert_tls_table_malformed_rejected<const N: usize, T>(
        valid: &[u8],
        other_magic: [u8; 4],
        decode: fn(&[u8]) -> Result<T, RecordLayerError>,
    ) {
        // Empty & short header (< 11 bytes).
        assert_eq!(decode(&[]).err(), Some(RecordLayerError::CorruptSnapshot));
        assert_eq!(
            decode(&valid[..10]).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Bad magic & cross-magic ("RVTF" <-> "RVTC").
        let mut bad_magic = valid.to_vec();
        bad_magic[0..4].copy_from_slice(b"XXXX");
        assert_eq!(
            decode(&bad_magic).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );
        let mut cross_magic = valid.to_vec();
        cross_magic[0..4].copy_from_slice(&other_magic);
        assert_eq!(
            decode(&cross_magic).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Bad version (0 and 2).
        for bad_ver in [0u16, 2u16] {
            let mut buf = valid.to_vec();
            buf[4..6].copy_from_slice(&bad_ver.to_le_bytes());
            assert_eq!(decode(&buf).err(), Some(RecordLayerError::CorruptSnapshot));
        }

        // Invalid SnapshotKind tag.
        let mut bad_kind = valid.to_vec();
        bad_kind[6] = 2;
        assert_eq!(
            decode(&bad_kind).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Excessive count (> MAX_RESTORE_SLOT_INDEX and u32::MAX).
        for bad_count in [(MAX_RESTORE_SLOT_INDEX + 1) as u32, u32::MAX] {
            let mut buf = valid.to_vec();
            buf[7..11].copy_from_slice(&bad_count.to_le_bytes());
            assert_eq!(decode(&buf).err(), Some(RecordLayerError::CorruptSnapshot));
        }

        // Mid-loop truncation: entry 0 decoded, entry 1 truncated before full row.
        let entry0_end = 11 + 4 + N + 4;
        assert_eq!(
            decode(&valid[..entry0_end + 8]).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Out-of-bounds leftover_len on entry 1 (after row bytes are copied into WipeRow).
        let mut bad_leftover = valid.to_vec();
        let entry1_leftover_len_off = entry0_end + 4 + N;
        bad_leftover[entry1_leftover_len_off..entry1_leftover_len_off + 4]
            .copy_from_slice(&1024u32.to_le_bytes());
        assert_eq!(
            decode(&bad_leftover).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Trailing bytes after valid payload.
        let mut trailing = valid.to_vec();
        trailing.push(0xFF);
        assert_eq!(
            decode(&trailing).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );
    }

    #[test]
    fn rvtf_and_rvtc_decode_reject_malformed_payloads() {
        let (table, _) = build_two_conn_tls_table();
        let full_bytes = table.snapshot_full(SnapshotKind::Transient).encode();
        let compact_bytes = table.snapshot_compact(SnapshotKind::Transient).encode();

        assert_tls_table_malformed_rejected::<FULL_ROW_BYTES, _>(
            &full_bytes,
            TLS_TABLE_COMPACT_MAGIC,
            TlsTableSnapshotFull::decode,
        );
        assert_tls_table_malformed_rejected::<COMPACT_ROW_BYTES, _>(
            &compact_bytes,
            TLS_TABLE_FULL_MAGIC,
            TlsTableSnapshotCompact::decode,
        );
    }
}
