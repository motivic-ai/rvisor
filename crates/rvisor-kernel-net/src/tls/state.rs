//! Plain-data serializable TLS 1.3 connection state (`SerializableTls13State`),
//! compact (`120`-byte) and full (`216`-byte) table row codecs, and shared record-layer
//! types (`RecordLayerError`, `DecryptedRecord`, `SnapshotKind`, `TlsConnStatus`).

use core::fmt;

use crate::tls::crypto::{
    CryptoError, SecretBuf, Tls13CipherSuite, derive_traffic_key_and_iv, wipe_bytes,
};

use super::table::TlsConnId;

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
}
