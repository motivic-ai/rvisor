//! Live TLS 1.3 record layer (`Tls13RecordLayer`) with RFC 8446 §4.6.3 `KeyUpdate`,
//! blue-green standby guard (Hazard S:D11.1), and lazy AEAD key-schedule expansion.

use core::fmt;

use crate::tls::crypto::{
    AeadCipher, SecretBuf, Tls13CipherSuite, derive_traffic_key_and_iv, ratchet_traffic_secret,
    wipe_bytes,
};

pub use super::state::{
    COMPACT_ROW_BYTES, CONTENT_TYPE_ALERT, CONTENT_TYPE_APPLICATION_DATA,
    CONTENT_TYPE_CHANGE_CIPHER_SPEC, CONTENT_TYPE_HANDSHAKE, DecryptedRecord, FULL_ROW_BYTES,
    HANDSHAKE_TYPE_KEY_UPDATE, KeyUpdateRequest, MAX_TLS13_CIPHERTEXT_LEN, MAX_TLS13_PLAINTEXT_LEN,
    RecordLayerError, SerializableTls13State, SnapshotKind, TlsConnStatus, compute_tls13_nonce,
};
pub use super::table::{TlsConnId, TlsConnTable, TlsTableSnapshotCompact, TlsTableSnapshotFull};

/// Non-snapshotted host side-table entry holding lazily expanded `ring` AEAD key schedules.
#[derive(Default, Debug)]
pub(super) struct AeadSideEntry {
    rx: Option<AeadCipher>,
    tx: Option<AeadCipher>,
}

impl AeadSideEntry {
    pub(super) fn is_expanded(&self) -> bool {
        self.rx.is_some() || self.tx.is_some()
    }

    pub(super) fn expand_both(
        &mut self,
        state: &mut SerializableTls13State,
    ) -> Result<(), RecordLayerError> {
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

pub(super) fn ensure_active_and_committed(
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

pub(super) fn encrypt_record_core(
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
    let (mut tx_key, klen, mut tx_iv) = derive_traffic_key_and_iv(suite, next.as_slice());
    let cipher_res =
        AeadCipher::new(suite, &tx_key[..klen as usize]).map_err(RecordLayerError::Crypto);
    let res = match cipher_res {
        Ok(cipher) => {
            state.server_app_traffic_secret = next.bytes;
            state.tx_key = tx_key;
            state.tx_iv = tx_iv;
            state.write_seq = 0;
            state.key_update_generation = state.key_update_generation.wrapping_add(1);
            ciphers.tx = Some(cipher);
            Ok(())
        }
        Err(e) => Err(e),
    };
    wipe_bytes(&mut tx_key);
    wipe_bytes(&mut tx_iv);
    res
}

fn ratchet_rx_core(
    state: &mut SerializableTls13State,
    ciphers: &mut AeadSideEntry,
) -> Result<(), RecordLayerError> {
    let suite = state.ensure_keys_derived()?;
    let cur = SecretBuf::from_slice(&state.client_app_traffic_secret[..state.secret_len as usize]);
    let next = ratchet_traffic_secret(suite, &cur);
    let (mut rx_key, klen, mut rx_iv) = derive_traffic_key_and_iv(suite, next.as_slice());
    let cipher_res =
        AeadCipher::new(suite, &rx_key[..klen as usize]).map_err(RecordLayerError::Crypto);
    let res = match cipher_res {
        Ok(cipher) => {
            state.client_app_traffic_secret = next.bytes;
            state.rx_key = rx_key;
            state.rx_iv = rx_iv;
            state.read_seq = 0;
            state.key_update_generation = state.key_update_generation.wrapping_add(1);
            ciphers.rx = Some(cipher);
            Ok(())
        }
        Err(e) => Err(e),
    };
    wipe_bytes(&mut rx_key);
    wipe_bytes(&mut rx_iv);
    res
}

pub(super) fn initiate_key_update_core(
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

pub(super) fn try_decrypt_next_core(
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
    pub(super) state: SerializableTls13State,
    suite: Option<Tls13CipherSuite>,
    pub(super) ciphers: AeadSideEntry,
    pub(super) standby: bool,
    pub(super) rx_deframer: Vec<u8>,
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
