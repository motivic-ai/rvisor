#![forbid(unsafe_code)]

//! Option A2: Minimal pure-Rust RFC 8446 TLS 1.3 Server Handshake + Direct Serializable Record Layer.
//!
//! Scoped strictly to rvisor Package T9's ingress termination requirements:
//! - Server-only, TLS 1.3 only (no TLS 1.2, no client auth / X.509 verification, no 0-RTT,
//!   no session tickets — Hazard D11.2).
//! - Supports `TLS_AES_128_GCM_SHA256`, `TLS_AES_256_GCM_SHA384`, `TLS_CHACHA20_POLY1305_SHA256`.
//! - X25519 ECDHE key exchange (with full `HelloRetryRequest` support when a client omits an
//!   X25519 key share in its initial `ClientHello`).
//! - Remote `CertificateVerify` signing via `RemoteSignerClient` (private keys never enter
//!   the warden; supports Ed25519 and ECDSA P-256).
//! - Direct ownership of `client_app_traffic_secret` and `server_app_traffic_secret` so the
//!   resulting `Tls13RecordLayer` supports arbitrary RFC 8446 §4.6.3 `KeyUpdate` before AND
//!   after transient migration/upgrade, with zero lost pipelined or partial ciphertext bytes!

use std::sync::Arc;

use rand_core::{OsRng, RngCore};
use subtle::ConstantTimeEq;

use crate::crypto_backend::{
    AeadBackend, AeadCipher, CryptoError, SecretBuf, Tls13CipherSuite, TranscriptHash,
    compute_finished_verify_data, derive_secret, derive_traffic_key_and_iv, hash_bytes,
    hkdf_extract,
};
use crate::record_layer::{
    CONTENT_TYPE_ALERT, CONTENT_TYPE_APPLICATION_DATA, CONTENT_TYPE_CHANGE_CIPHER_SPEC,
    CONTENT_TYPE_HANDSHAKE, MAX_TLS13_CIPHERTEXT_LEN, SerializableTls13State, Tls13RecordLayer,
    compute_tls13_nonce,
};
use crate::worker_signer::{
    RemoteSignError, RemoteSignerClient, TLS13_SERVER_VERIFY_PREFIX, TlsSignatureScheme,
};

const EXT_SERVER_NAME: u16 = 0x0000;
const EXT_SUPPORTED_GROUPS: u16 = 0x000a;
const EXT_SIGNATURE_ALGORITHMS: u16 = 0x000d;
const EXT_SUPPORTED_VERSIONS: u16 = 0x002b;
const EXT_KEY_SHARE: u16 = 0x0033;

const GROUP_X25519: u16 = 0x001d;
const TLS_VERSION_1_3: u16 = 0x0304;

const HS_CLIENT_HELLO: u8 = 1;
const HS_SERVER_HELLO: u8 = 2;
const HS_ENCRYPTED_EXTENSIONS: u8 = 8;
const HS_CERTIFICATE: u8 = 11;
const HS_CERTIFICATE_VERIFY: u8 = 15;
const HS_FINISHED: u8 = 20;
const HS_MESSAGE_HASH: u8 = 254;

/// RFC 8446 §4.1.3 HelloRetryRequest magic ServerHello.random.
const HELLO_RETRY_REQUEST_RANDOM: [u8; 32] = [
    0xCF, 0x21, 0xAD, 0x74, 0xE5, 0x9A, 0x61, 0x11, 0xBE, 0x1D, 0x8C, 0x02, 0x1E, 0x65, 0xB8, 0x91,
    0xC2, 0xA2, 0x11, 0x16, 0x7A, 0xBB, 0x8C, 0x5E, 0x07, 0x9E, 0x09, 0xE2, 0xC8, 0xA8, 0x33, 0x9C,
];

/// Which X25519 ECDHE implementation to use for Option A2 benchmarking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcdheBackend {
    /// Pure-Rust `x25519-dalek`.
    PureRustDalek,
    /// C/asm `ring::agreement::X25519`.
    Ring,
}

/// Configuration for the custom TLS 1.3 server handshake (Option A2).
#[derive(Clone)]
pub struct CustomTls13Config {
    /// DER-encoded certificate chain (leaf first). Contains NO private key material.
    pub cert_chain_der: Vec<Vec<u8>>,
    /// Remote worker signer handle (sends ONLY the 130/146-byte CertificateVerify context).
    pub remote_signer: Arc<dyn RemoteSignerClient>,
    /// Server preference order of TLS 1.3 cipher suites.
    pub cipher_suites: Vec<Tls13CipherSuite>,
    /// AEAD backend for handshake encryption and resulting record layer.
    pub aead_backend: AeadBackend,
    /// X25519 ECDHE backend.
    pub ecdhe_backend: EcdheBackend,
}

impl CustomTls13Config {
    pub fn new(
        cert_chain_der: Vec<Vec<u8>>,
        remote_signer: Arc<dyn RemoteSignerClient>,
        aead_backend: AeadBackend,
        ecdhe_backend: EcdheBackend,
    ) -> Self {
        Self {
            cert_chain_der,
            remote_signer,
            cipher_suites: vec![
                Tls13CipherSuite::Aes128GcmSha256,
                Tls13CipherSuite::Aes256GcmSha384,
                Tls13CipherSuite::ChaCha20Poly1305Sha256,
            ],
            aead_backend,
            ecdhe_backend,
        }
    }
}

/// Handshake errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomTls13Error {
    DecodeError(&'static str),
    ProtocolVersionUnsupported,
    NoSharedCipherSuite,
    NoSharedSignatureAlgorithm,
    NoX25519Support,
    InvalidPeerKeyShare,
    RemoteSign(RemoteSignError),
    DecryptError,
    BadFinishedMac,
    UnexpectedMessage(&'static str),
    PeerAlert { level: u8, description: u8 },
    Crypto(CryptoError),
}

impl core::fmt::Display for CustomTls13Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for CustomTls13Error {}

/// Completed Option A2 handshake result.
pub struct CustomTls13Established {
    /// Live serializable record layer (with FULL `client_app_traffic_secret` and
    /// `server_app_traffic_secret` and any pipelined post-`Finished` raw ciphertext
    /// already queued in `rx_deframer`!).
    pub record_layer: Tls13RecordLayer,
    /// Negotiated cipher suite.
    pub suite: Tls13CipherSuite,
    /// Client SNI hostname if offered.
    pub server_name: Option<String>,
}

enum Phase {
    AwaitClientHello {
        sent_hrr: bool,
        hrr_suite: Option<Tls13CipherSuite>,
        hrr_transcript: Option<Box<TranscriptHash>>,
    },
    AwaitClientFinished(Box<AwaitClientFinishedState>),
    Completed,
}

struct AwaitClientFinishedState {
    suite: Tls13CipherSuite,
    server_name: Option<String>,
    client_hs_secret: SecretBuf,
    client_hs_cipher: AeadCipher,
    client_hs_iv: [u8; 12],
    client_hs_seq: u64,
    transcript_hash_sf: SecretBuf,
    client_app_secret: SecretBuf,
    server_app_secret: SecretBuf,
    hs_reassembly: Vec<u8>,
}

/// Streaming RFC 8446 TLS 1.3 server handshake state machine.
pub struct CustomTls13ServerHandshake {
    config: CustomTls13Config,
    phase: Phase,
    rx_buf: Vec<u8>,
    tx_buf: Vec<u8>,
    client_hello_reassembly: Vec<u8>,
}

impl CustomTls13ServerHandshake {
    pub fn new(config: CustomTls13Config) -> Self {
        Self {
            config,
            phase: Phase::AwaitClientHello {
                sent_hrr: false,
                hrr_suite: None,
                hrr_transcript: None,
            },
            rx_buf: Vec::with_capacity(2048),
            tx_buf: Vec::with_capacity(4096),
            client_hello_reassembly: Vec::new(),
        }
    }

    /// Feeds raw TCP ciphertext/handshake bytes received from the client.
    pub fn feed_rx(&mut self, data: &[u8]) {
        self.rx_buf.extend_from_slice(data);
    }

    /// Takes any TLS records queued to transmit to the client.
    pub fn take_tx(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.tx_buf)
    }

    pub fn has_pending_tx(&self) -> bool {
        !self.tx_buf.is_empty()
    }

    /// Advances the handshake state machine as far as possible with currently buffered `rx_buf`.
    ///
    /// Returns:
    /// - `Ok(None)` when waiting for more client bytes.
    /// - `Ok(Some(established))` as soon as Client `Finished` is verified!
    ///   Any trailing bytes remaining in `rx_buf` (pipelined `ApplicationData`, `KeyUpdate`,
    ///   or partial records) are transferred untouched into `established.record_layer`.
    pub fn poll(&mut self) -> Result<Option<CustomTls13Established>, CustomTls13Error> {
        loop {
            match &self.phase {
                Phase::AwaitClientHello { .. } => {
                    let Some(ch_msg) = self.try_read_plaintext_handshake_msg()? else {
                        return Ok(None);
                    };
                    self.handle_client_hello(&ch_msg)?;
                }
                Phase::AwaitClientFinished { .. } => {
                    if let Some(est) = self.poll_client_finished()? {
                        self.phase = Phase::Completed;
                        return Ok(Some(est));
                    }
                    return Ok(None);
                }
                Phase::Completed => {
                    return Err(CustomTls13Error::UnexpectedMessage(
                        "handshake already completed",
                    ));
                }
            }
        }
    }

    /// Reads one complete plaintext Handshake message (supporting fragmentation across records).
    fn try_read_plaintext_handshake_msg(&mut self) -> Result<Option<Vec<u8>>, CustomTls13Error> {
        loop {
            if self.client_hello_reassembly.len() >= 4 {
                let msg_len = u32::from_be_bytes([
                    0,
                    self.client_hello_reassembly[1],
                    self.client_hello_reassembly[2],
                    self.client_hello_reassembly[3],
                ]) as usize;
                let total = 4 + msg_len;
                if self.client_hello_reassembly.len() >= total {
                    let msg: Vec<u8> = self.client_hello_reassembly.drain(..total).collect();
                    return Ok(Some(msg));
                }
            }

            // Need another TLS record from rx_buf
            if self.rx_buf.len() < 5 {
                return Ok(None);
            }
            let rec_type = self.rx_buf[0];
            let rec_len = u16::from_be_bytes([self.rx_buf[3], self.rx_buf[4]]) as usize;
            if rec_len > MAX_TLS13_CIPHERTEXT_LEN {
                return Err(CustomTls13Error::DecodeError("record overflow"));
            }
            if self.rx_buf.len() < 5 + rec_len {
                return Ok(None);
            }
            let payload: Vec<u8> = self.rx_buf.drain(..5 + rec_len).skip(5).collect();
            match rec_type {
                CONTENT_TYPE_HANDSHAKE => {
                    self.client_hello_reassembly.extend_from_slice(&payload);
                }
                CONTENT_TYPE_CHANGE_CIPHER_SPEC => {
                    if payload != [1u8] {
                        return Err(CustomTls13Error::DecodeError("invalid CCS"));
                    }
                }
                CONTENT_TYPE_ALERT => {
                    if payload.len() == 2 {
                        return Err(CustomTls13Error::PeerAlert {
                            level: payload[0],
                            description: payload[1],
                        });
                    }
                    return Err(CustomTls13Error::DecodeError("malformed alert"));
                }
                _ => {
                    return Err(CustomTls13Error::UnexpectedMessage(
                        "expected plaintext handshake record",
                    ));
                }
            }
        }
    }

    fn handle_client_hello(&mut self, ch_msg: &[u8]) -> Result<(), CustomTls13Error> {
        let ch = parse_client_hello(ch_msg)?;
        if !ch.supports_tls13 {
            return Err(CustomTls13Error::ProtocolVersionUnsupported);
        }

        // Pick first mutually supported cipher suite by server preference.
        let suite = self
            .config
            .cipher_suites
            .iter()
            .copied()
            .find(|s| ch.cipher_suites.contains(&s.wire_id()))
            .ok_or(CustomTls13Error::NoSharedCipherSuite)?;

        // Check client accepts our remote signer's signature scheme.
        let our_scheme = self.config.remote_signer.scheme();
        if !ch.signature_algorithms.contains(&our_scheme.wire_id()) {
            return Err(CustomTls13Error::NoSharedSignatureAlgorithm);
        }

        let (sent_hrr, hrr_suite, hrr_transcript) = match &mut self.phase {
            Phase::AwaitClientHello {
                sent_hrr,
                hrr_suite,
                hrr_transcript,
            } => (*sent_hrr, *hrr_suite, hrr_transcript.take()),
            _ => unreachable!(),
        };

        if let Some(prev_suite) = hrr_suite
            && prev_suite != suite
        {
            return Err(CustomTls13Error::UnexpectedMessage(
                "cipher suite changed after HRR",
            ));
        }

        // Check for X25519 key share; if absent and we haven't sent HRR yet, send HRR.
        let Some(client_x25519_pub) = ch.x25519_key_share else {
            if sent_hrr || !ch.supported_groups.contains(&GROUP_X25519) {
                return Err(CustomTls13Error::NoX25519Support);
            }
            // RFC 8446 §4.4.1: replace ClientHello1 in transcript with synthetic message_hash.
            let ch1_hash = hash_bytes(suite, ch_msg);
            let mut synth = Vec::with_capacity(4 + ch1_hash.as_slice().len());
            synth.push(HS_MESSAGE_HASH);
            synth.extend_from_slice(&[0, 0, ch1_hash.as_slice().len() as u8]);
            synth.extend_from_slice(ch1_hash.as_slice());

            let hrr_msg = build_hello_retry_request(&ch.legacy_session_id, suite);
            let mut transcript = TranscriptHash::new(suite);
            transcript.update(&synth);
            transcript.update(&hrr_msg);

            write_plaintext_record(&mut self.tx_buf, CONTENT_TYPE_HANDSHAKE, &hrr_msg);
            if !ch.legacy_session_id.is_empty() {
                write_plaintext_record(&mut self.tx_buf, CONTENT_TYPE_CHANGE_CIPHER_SPEC, &[1u8]);
            }

            self.phase = Phase::AwaitClientHello {
                sent_hrr: true,
                hrr_suite: Some(suite),
                hrr_transcript: Some(Box::new(transcript)),
            };
            return Ok(());
        };

        // Compute ephemeral X25519 server keypair and ECDHE shared secret.
        let (server_x25519_pub, shared_secret) =
            perform_x25519_ecdhe(self.config.ecdhe_backend, &client_x25519_pub)?;

        // Build ServerHello
        let mut server_random = [0u8; 32];
        OsRng.fill_bytes(&mut server_random);
        let sh_msg = build_server_hello(
            &server_random,
            &ch.legacy_session_id,
            suite,
            &server_x25519_pub,
        );

        let mut transcript = hrr_transcript
            .map(|b| *b)
            .unwrap_or_else(|| TranscriptHash::new(suite));
        transcript.update(ch_msg);
        transcript.update(&sh_msg);
        let hash_ch_sh = transcript.current_hash();

        // RFC 8446 §7.1 Key Schedule
        let zeros = [0u8; 48];
        let hlen = suite.hash_len();
        let empty_hash = hash_bytes(suite, &[]);

        let early_secret = hkdf_extract(suite, None, &zeros[..hlen]);
        let derived_early = derive_secret(
            suite,
            early_secret.as_slice(),
            b"derived",
            empty_hash.as_slice(),
        );
        let handshake_secret = hkdf_extract(suite, Some(derived_early.as_slice()), &shared_secret);

        let client_hs_secret = derive_secret(
            suite,
            handshake_secret.as_slice(),
            b"c hs traffic",
            hash_ch_sh.as_slice(),
        );
        let server_hs_secret = derive_secret(
            suite,
            handshake_secret.as_slice(),
            b"s hs traffic",
            hash_ch_sh.as_slice(),
        );

        let derived_hs = derive_secret(
            suite,
            handshake_secret.as_slice(),
            b"derived",
            empty_hash.as_slice(),
        );
        let master_secret = hkdf_extract(suite, Some(derived_hs.as_slice()), &zeros[..hlen]);

        // Emit plaintext ServerHello (+ optional middlebox compat CCS if not already sent in HRR)
        write_plaintext_record(&mut self.tx_buf, CONTENT_TYPE_HANDSHAKE, &sh_msg);
        if !sent_hrr && !ch.legacy_session_id.is_empty() {
            write_plaintext_record(&mut self.tx_buf, CONTENT_TYPE_CHANGE_CIPHER_SPEC, &[1u8]);
        }

        // Build encrypted server handshake flight:
        // 1. EncryptedExtensions (empty extensions list)
        let ee_msg = [HS_ENCRYPTED_EXTENSIONS, 0, 0, 2, 0, 0];
        transcript.update(&ee_msg);

        // 2. Certificate
        let cert_msg = build_certificate_msg(&self.config.cert_chain_der);
        transcript.update(&cert_msg);

        // 3. CertificateVerify — signed REMOTELY by WorkerRemoteSigner!
        let hash_up_to_cert = transcript.current_hash();
        let mut verify_input = Vec::with_capacity(98 + hlen);
        verify_input.extend_from_slice(&TLS13_SERVER_VERIFY_PREFIX);
        verify_input.extend_from_slice(hash_up_to_cert.as_slice());

        let signature = self
            .config
            .remote_signer
            .sign_certificate_verify(&verify_input)
            .map_err(CustomTls13Error::RemoteSign)?;
        let cv_msg = build_certificate_verify_msg(our_scheme, &signature);
        transcript.update(&cv_msg);

        // 4. Server Finished
        let hash_up_to_cv = transcript.current_hash();
        let server_verify_data = compute_finished_verify_data(
            suite,
            server_hs_secret.as_slice(),
            hash_up_to_cv.as_slice(),
        );
        let mut sf_msg = Vec::with_capacity(4 + hlen);
        sf_msg.push(HS_FINISHED);
        sf_msg.extend_from_slice(&[0, 0, hlen as u8]);
        sf_msg.extend_from_slice(server_verify_data.as_slice());
        transcript.update(&sf_msg);

        let transcript_hash_sf = transcript.current_hash();

        // Encrypt the entire server handshake flight in a single TLS 1.3 handshake record
        // (or chunked <= 16 KiB if certificate chain is large) using server_hs_secret.
        let mut flight_plain =
            Vec::with_capacity(ee_msg.len() + cert_msg.len() + cv_msg.len() + sf_msg.len());
        flight_plain.extend_from_slice(&ee_msg);
        flight_plain.extend_from_slice(&cert_msg);
        flight_plain.extend_from_slice(&cv_msg);
        flight_plain.extend_from_slice(&sf_msg);

        let (s_hs_key, klen, s_hs_iv) =
            derive_traffic_key_and_iv(suite, server_hs_secret.as_slice());
        let s_hs_cipher =
            AeadCipher::new(self.config.aead_backend, suite, &s_hs_key[..klen as usize])
                .map_err(CustomTls13Error::Crypto)?;
        for (s_hs_seq, chunk) in flight_plain.chunks(16_384).enumerate() {
            write_encrypted_hs_record(
                &mut self.tx_buf,
                &s_hs_cipher,
                &s_hs_iv,
                s_hs_seq as u64,
                chunk,
            )?;
        }

        // Derive application traffic secrets (RFC 8446 §7.1: computed over Hash(CH..ServerFinished)).
        // Notice: ZERO NewSessionTicket messages are ever emitted (Hazard D11.2).
        let client_app_secret = derive_secret(
            suite,
            master_secret.as_slice(),
            b"c ap traffic",
            transcript_hash_sf.as_slice(),
        );
        let server_app_secret = derive_secret(
            suite,
            master_secret.as_slice(),
            b"s ap traffic",
            transcript_hash_sf.as_slice(),
        );

        let (c_hs_key, c_klen, c_hs_iv) =
            derive_traffic_key_and_iv(suite, client_hs_secret.as_slice());
        let client_hs_cipher = AeadCipher::new(
            self.config.aead_backend,
            suite,
            &c_hs_key[..c_klen as usize],
        )
        .map_err(CustomTls13Error::Crypto)?;

        self.phase = Phase::AwaitClientFinished(Box::new(AwaitClientFinishedState {
            suite,
            server_name: ch.server_name,
            client_hs_secret,
            client_hs_cipher,
            client_hs_iv: c_hs_iv,
            client_hs_seq: 0,
            transcript_hash_sf,
            client_app_secret,
            server_app_secret,
            hs_reassembly: Vec::new(),
        }));

        Ok(())
    }

    fn poll_client_finished(&mut self) -> Result<Option<CustomTls13Established>, CustomTls13Error> {
        let Phase::AwaitClientFinished(state) = &mut self.phase else {
            unreachable!();
        };
        let AwaitClientFinishedState {
            suite,
            server_name,
            client_hs_secret,
            client_hs_cipher,
            client_hs_iv,
            client_hs_seq,
            transcript_hash_sf,
            client_app_secret,
            server_app_secret,
            hs_reassembly,
        } = &mut **state;

        let expected_fin_len = suite.hash_len();

        loop {
            // Check if a complete Client Finished message is already in hs_reassembly.
            if hs_reassembly.len() >= 4 {
                let msg_type = hs_reassembly[0];
                let msg_len =
                    u32::from_be_bytes([0, hs_reassembly[1], hs_reassembly[2], hs_reassembly[3]])
                        as usize;
                if msg_type != HS_FINISHED || msg_len != expected_fin_len {
                    return Err(CustomTls13Error::UnexpectedMessage(
                        "expected client Finished message",
                    ));
                }
                let total = 4 + msg_len;
                if hs_reassembly.len() >= total {
                    let received_mac = &hs_reassembly[4..total];
                    let expected_mac = compute_finished_verify_data(
                        *suite,
                        client_hs_secret.as_slice(),
                        transcript_hash_sf.as_slice(),
                    );
                    if !bool::from(received_mac.ct_eq(expected_mac.as_slice())) {
                        return Err(CustomTls13Error::BadFinishedMac);
                    }
                    if hs_reassembly.len() > total {
                        return Err(CustomTls13Error::UnexpectedMessage(
                            "unexpected extra handshake bytes after client Finished",
                        ));
                    }

                    // Build serializable record layer with FULL application traffic secrets!
                    // Any remaining raw bytes in self.rx_buf (pipelined AppData / KeyUpdate /
                    // partial records) are transferred untouched to record_layer.rx_deframer!
                    let state = SerializableTls13State::from_traffic_secrets(
                        *suite,
                        client_app_secret,
                        server_app_secret,
                        0,
                        0,
                    );
                    let mut record_layer =
                        Tls13RecordLayer::from_state(state, self.config.aead_backend)
                            .expect("valid state");
                    let leftover = core::mem::take(&mut self.rx_buf);
                    if !leftover.is_empty() {
                        record_layer.push_rx_ciphertext(&leftover);
                    }
                    return Ok(Some(CustomTls13Established {
                        record_layer,
                        suite: *suite,
                        server_name: server_name.clone(),
                    }));
                }
            }

            // Deframe one record from self.rx_buf
            if self.rx_buf.len() < 5 {
                return Ok(None);
            }
            let header: [u8; 5] = self.rx_buf[..5].try_into().unwrap();
            let outer_type = header[0];
            let payload_len = u16::from_be_bytes([header[3], header[4]]) as usize;
            if payload_len > MAX_TLS13_CIPHERTEXT_LEN {
                return Err(CustomTls13Error::DecodeError("record overflow"));
            }
            if self.rx_buf.len() < 5 + payload_len {
                return Ok(None);
            }

            let mut record: Vec<u8> = self.rx_buf.drain(..5 + payload_len).collect();
            if outer_type == CONTENT_TYPE_CHANGE_CIPHER_SPEC {
                if payload_len == 1 && record[5] == 1 {
                    continue;
                }
                return Err(CustomTls13Error::DecodeError("invalid client CCS"));
            }
            if outer_type != CONTENT_TYPE_APPLICATION_DATA {
                return Err(CustomTls13Error::UnexpectedMessage(
                    "expected encrypted client Finished record",
                ));
            }

            let nonce = compute_tls13_nonce(client_hs_iv, *client_hs_seq);
            let pt_len = client_hs_cipher
                .open_in_place_combined(&nonce, &header, &mut record[5..])
                .map_err(|_| CustomTls13Error::DecryptError)?;
            *client_hs_seq += 1;

            let inner = &record[5..5 + pt_len];
            let Some(ct_pos) = inner.iter().rposition(|&b| b != 0) else {
                return Err(CustomTls13Error::DecodeError("empty inner plaintext"));
            };
            let inner_type = inner[ct_pos];
            let content = &inner[..ct_pos];

            match inner_type {
                CONTENT_TYPE_HANDSHAKE => {
                    hs_reassembly.extend_from_slice(content);
                }
                CONTENT_TYPE_ALERT => {
                    if content.len() == 2 {
                        return Err(CustomTls13Error::PeerAlert {
                            level: content[0],
                            description: content[1],
                        });
                    }
                    return Err(CustomTls13Error::DecodeError("malformed encrypted alert"));
                }
                _ => {
                    return Err(CustomTls13Error::UnexpectedMessage(
                        "unexpected record type while awaiting client Finished",
                    ));
                }
            }
        }
    }
}

struct ParsedClientHello {
    legacy_session_id: Vec<u8>,
    cipher_suites: Vec<u16>,
    supports_tls13: bool,
    supported_groups: Vec<u16>,
    signature_algorithms: Vec<u16>,
    x25519_key_share: Option<[u8; 32]>,
    server_name: Option<String>,
}

fn parse_client_hello(msg: &[u8]) -> Result<ParsedClientHello, CustomTls13Error> {
    if msg.len() < 4 || msg[0] != HS_CLIENT_HELLO {
        return Err(CustomTls13Error::UnexpectedMessage("expected ClientHello"));
    }
    let body_len = u32::from_be_bytes([0, msg[1], msg[2], msg[3]]) as usize;
    if msg.len() != 4 + body_len {
        return Err(CustomTls13Error::DecodeError("ClientHello length mismatch"));
    }
    let mut cur = &msg[4..];

    // legacy_version (2) + random (32)
    if cur.len() < 34 {
        return Err(CustomTls13Error::DecodeError("ClientHello truncated"));
    }
    cur = &cur[34..];

    // legacy_session_id
    if cur.is_empty() {
        return Err(CustomTls13Error::DecodeError("missing session id len"));
    }
    let sid_len = cur[0] as usize;
    cur = &cur[1..];
    if sid_len > 32 || cur.len() < sid_len {
        return Err(CustomTls13Error::DecodeError("invalid session id"));
    }
    let legacy_session_id = cur[..sid_len].to_vec();
    cur = &cur[sid_len..];

    // cipher_suites
    if cur.len() < 2 {
        return Err(CustomTls13Error::DecodeError("missing cipher_suites"));
    }
    let cs_len = u16::from_be_bytes([cur[0], cur[1]]) as usize;
    cur = &cur[2..];
    if cs_len == 0 || !cs_len.is_multiple_of(2) || cur.len() < cs_len {
        return Err(CustomTls13Error::DecodeError("invalid cipher_suites"));
    }
    let mut cipher_suites = Vec::with_capacity(cs_len / 2);
    for &pair in cur[..cs_len].as_chunks::<2>().0 {
        cipher_suites.push(u16::from_be_bytes(pair));
    }
    cur = &cur[cs_len..];

    // legacy_compression_methods
    if cur.is_empty() {
        return Err(CustomTls13Error::DecodeError("missing compression methods"));
    }
    let comp_len = cur[0] as usize;
    cur = &cur[1..];
    if comp_len == 0 || cur.len() < comp_len || !cur[..comp_len].contains(&0u8) {
        return Err(CustomTls13Error::DecodeError("invalid compression methods"));
    }
    cur = &cur[comp_len..];

    // extensions
    if cur.len() < 2 {
        return Err(CustomTls13Error::ProtocolVersionUnsupported);
    }
    let exts_len = u16::from_be_bytes([cur[0], cur[1]]) as usize;
    cur = &cur[2..];
    if cur.len() != exts_len {
        return Err(CustomTls13Error::DecodeError("extensions length mismatch"));
    }

    let mut supports_tls13 = false;
    let mut supported_groups = Vec::new();
    let mut signature_algorithms = Vec::new();
    let mut x25519_key_share = None;
    let mut server_name = None;

    while !cur.is_empty() {
        if cur.len() < 4 {
            return Err(CustomTls13Error::DecodeError("truncated extension header"));
        }
        let ext_type = u16::from_be_bytes([cur[0], cur[1]]);
        let ext_len = u16::from_be_bytes([cur[2], cur[3]]) as usize;
        cur = &cur[4..];
        if cur.len() < ext_len {
            return Err(CustomTls13Error::DecodeError("truncated extension body"));
        }
        let body = &cur[..ext_len];
        cur = &cur[ext_len..];

        match ext_type {
            EXT_SUPPORTED_VERSIONS => {
                if body.is_empty() {
                    return Err(CustomTls13Error::DecodeError("empty supported_versions"));
                }
                let vlen = body[0] as usize;
                if !vlen.is_multiple_of(2) || body.len() != 1 + vlen {
                    return Err(CustomTls13Error::DecodeError("invalid supported_versions"));
                }
                for &pair in body[1..].as_chunks::<2>().0 {
                    if u16::from_be_bytes(pair) == TLS_VERSION_1_3 {
                        supports_tls13 = true;
                    }
                }
            }
            EXT_SUPPORTED_GROUPS => {
                if body.len() < 2 {
                    return Err(CustomTls13Error::DecodeError("invalid supported_groups"));
                }
                let glen = u16::from_be_bytes([body[0], body[1]]) as usize;
                if !glen.is_multiple_of(2) || body.len() != 2 + glen {
                    return Err(CustomTls13Error::DecodeError("invalid supported_groups"));
                }
                for &pair in body[2..].as_chunks::<2>().0 {
                    supported_groups.push(u16::from_be_bytes(pair));
                }
            }
            EXT_SIGNATURE_ALGORITHMS => {
                if body.len() < 2 {
                    return Err(CustomTls13Error::DecodeError(
                        "invalid signature_algorithms",
                    ));
                }
                let slen = u16::from_be_bytes([body[0], body[1]]) as usize;
                if !slen.is_multiple_of(2) || body.len() != 2 + slen {
                    return Err(CustomTls13Error::DecodeError(
                        "invalid signature_algorithms",
                    ));
                }
                for &pair in body[2..].as_chunks::<2>().0 {
                    signature_algorithms.push(u16::from_be_bytes(pair));
                }
            }
            EXT_KEY_SHARE => {
                if body.len() < 2 {
                    return Err(CustomTls13Error::DecodeError("invalid key_share"));
                }
                let klen = u16::from_be_bytes([body[0], body[1]]) as usize;
                if body.len() != 2 + klen {
                    return Err(CustomTls13Error::DecodeError("invalid key_share length"));
                }
                let mut ks = &body[2..];
                while !ks.is_empty() {
                    if ks.len() < 4 {
                        return Err(CustomTls13Error::DecodeError("truncated key_share entry"));
                    }
                    let group = u16::from_be_bytes([ks[0], ks[1]]);
                    let elen = u16::from_be_bytes([ks[2], ks[3]]) as usize;
                    ks = &ks[4..];
                    if ks.len() < elen {
                        return Err(CustomTls13Error::DecodeError("truncated key_share bytes"));
                    }
                    if group == GROUP_X25519 && elen == 32 {
                        let mut pk = [0u8; 32];
                        pk.copy_from_slice(&ks[..32]);
                        x25519_key_share = Some(pk);
                    }
                    ks = &ks[elen..];
                }
            }
            EXT_SERVER_NAME if body.len() >= 5 => {
                let list_len = u16::from_be_bytes([body[0], body[1]]) as usize;
                if body.len() == 2 + list_len && body[2] == 0 {
                    let name_len = u16::from_be_bytes([body[3], body[4]]) as usize;
                    if body.len() >= 5 + name_len
                        && let Ok(s) = std::str::from_utf8(&body[5..5 + name_len])
                    {
                        server_name = Some(s.to_owned());
                    }
                }
            }
            _ => {}
        }
    }

    Ok(ParsedClientHello {
        legacy_session_id,
        cipher_suites,
        supports_tls13,
        supported_groups,
        signature_algorithms,
        x25519_key_share,
        server_name,
    })
}

fn perform_x25519_ecdhe(
    backend: EcdheBackend,
    peer_pub: &[u8; 32],
) -> Result<([u8; 32], [u8; 32]), CustomTls13Error> {
    match backend {
        EcdheBackend::PureRustDalek => {
            let secret = x25519_dalek::EphemeralSecret::random_from_rng(OsRng);
            let public = x25519_dalek::PublicKey::from(&secret);
            let peer = x25519_dalek::PublicKey::from(*peer_pub);
            let shared = secret.diffie_hellman(&peer);
            if !shared.was_contributory() {
                return Err(CustomTls13Error::InvalidPeerKeyShare);
            }
            Ok((public.to_bytes(), shared.to_bytes()))
        }
        EcdheBackend::Ring => {
            let rng = ring::rand::SystemRandom::new();
            let my_priv =
                ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::X25519, &rng)
                    .map_err(|_| CustomTls13Error::InvalidPeerKeyShare)?;
            let my_pub = my_priv
                .compute_public_key()
                .map_err(|_| CustomTls13Error::InvalidPeerKeyShare)?;
            let mut pub_arr = [0u8; 32];
            pub_arr.copy_from_slice(my_pub.as_ref());
            let peer = ring::agreement::UnparsedPublicKey::new(&ring::agreement::X25519, peer_pub);
            let mut shared_arr = [0u8; 32];
            ring::agreement::agree_ephemeral(my_priv, &peer, |key_material| {
                shared_arr.copy_from_slice(key_material);
            })
            .map_err(|_| CustomTls13Error::InvalidPeerKeyShare)?;
            if shared_arr.iter().all(|&b| b == 0) {
                return Err(CustomTls13Error::InvalidPeerKeyShare);
            }
            Ok((pub_arr, shared_arr))
        }
    }
}

fn build_server_hello(
    server_random: &[u8; 32],
    legacy_session_id: &[u8],
    suite: Tls13CipherSuite,
    server_x25519_pub: &[u8; 32],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(128);
    // legacy_version = TLS 1.2 (0x0303)
    body.extend_from_slice(&[0x03, 0x03]);
    body.extend_from_slice(server_random);
    body.push(legacy_session_id.len() as u8);
    body.extend_from_slice(legacy_session_id);
    body.extend_from_slice(&suite.wire_id().to_be_bytes());
    body.push(0x00); // legacy_compression_method = null

    // Extensions: supported_versions (6 bytes) + key_share (40 bytes) = 46 bytes
    let mut exts = Vec::with_capacity(46);
    // supported_versions
    exts.extend_from_slice(&EXT_SUPPORTED_VERSIONS.to_be_bytes());
    exts.extend_from_slice(&2u16.to_be_bytes());
    exts.extend_from_slice(&TLS_VERSION_1_3.to_be_bytes());
    // key_share
    exts.extend_from_slice(&EXT_KEY_SHARE.to_be_bytes());
    exts.extend_from_slice(&36u16.to_be_bytes());
    exts.extend_from_slice(&GROUP_X25519.to_be_bytes());
    exts.extend_from_slice(&32u16.to_be_bytes());
    exts.extend_from_slice(server_x25519_pub);

    body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    body.extend_from_slice(&exts);

    wrap_handshake_msg(HS_SERVER_HELLO, &body)
}

fn build_hello_retry_request(legacy_session_id: &[u8], suite: Tls13CipherSuite) -> Vec<u8> {
    let mut body = Vec::with_capacity(96);
    body.extend_from_slice(&[0x03, 0x03]);
    body.extend_from_slice(&HELLO_RETRY_REQUEST_RANDOM);
    body.push(legacy_session_id.len() as u8);
    body.extend_from_slice(legacy_session_id);
    body.extend_from_slice(&suite.wire_id().to_be_bytes());
    body.push(0x00);

    let mut exts = Vec::with_capacity(12);
    exts.extend_from_slice(&EXT_SUPPORTED_VERSIONS.to_be_bytes());
    exts.extend_from_slice(&2u16.to_be_bytes());
    exts.extend_from_slice(&TLS_VERSION_1_3.to_be_bytes());
    exts.extend_from_slice(&EXT_KEY_SHARE.to_be_bytes());
    exts.extend_from_slice(&2u16.to_be_bytes());
    exts.extend_from_slice(&GROUP_X25519.to_be_bytes());

    body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    body.extend_from_slice(&exts);

    wrap_handshake_msg(HS_SERVER_HELLO, &body)
}

fn build_certificate_msg(cert_chain_der: &[Vec<u8>]) -> Vec<u8> {
    let mut list = Vec::new();
    for cert in cert_chain_der {
        let len = cert.len();
        list.push(((len >> 16) & 0xff) as u8);
        list.push(((len >> 8) & 0xff) as u8);
        list.push((len & 0xff) as u8);
        list.extend_from_slice(cert);
        // Empty per-certificate extensions
        list.extend_from_slice(&[0, 0]);
    }
    let mut body = Vec::with_capacity(4 + list.len());
    body.push(0); // empty certificate_request_context
    let l = list.len();
    body.push(((l >> 16) & 0xff) as u8);
    body.push(((l >> 8) & 0xff) as u8);
    body.push((l & 0xff) as u8);
    body.extend_from_slice(&list);

    wrap_handshake_msg(HS_CERTIFICATE, &body)
}

fn build_certificate_verify_msg(scheme: TlsSignatureScheme, sig: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + sig.len());
    body.extend_from_slice(&scheme.wire_id().to_be_bytes());
    body.extend_from_slice(&(sig.len() as u16).to_be_bytes());
    body.extend_from_slice(sig);
    wrap_handshake_msg(HS_CERTIFICATE_VERIFY, &body)
}

fn wrap_handshake_msg(msg_type: u8, body: &[u8]) -> Vec<u8> {
    let len = body.len();
    let mut out = Vec::with_capacity(4 + len);
    out.push(msg_type);
    out.push(((len >> 16) & 0xff) as u8);
    out.push(((len >> 8) & 0xff) as u8);
    out.push((len & 0xff) as u8);
    out.extend_from_slice(body);
    out
}

fn write_plaintext_record(out: &mut Vec<u8>, content_type: u8, payload: &[u8]) {
    out.reserve(5 + payload.len());
    out.push(content_type);
    out.extend_from_slice(&[0x03, 0x03]);
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
}

fn write_encrypted_hs_record(
    out: &mut Vec<u8>,
    cipher: &AeadCipher,
    iv: &[u8; 12],
    seq: u64,
    plaintext: &[u8],
) -> Result<(), CustomTls13Error> {
    let enc_len = plaintext.len() + 1 + 16;
    let header = [
        CONTENT_TYPE_APPLICATION_DATA,
        0x03,
        0x03,
        (enc_len >> 8) as u8,
        (enc_len & 0xff) as u8,
    ];
    let start = out.len();
    out.reserve(5 + enc_len);
    out.extend_from_slice(&header);
    out.extend_from_slice(plaintext);
    out.push(CONTENT_TYPE_HANDSHAKE);

    let nonce = compute_tls13_nonce(iv, seq);
    let tag = cipher
        .seal_in_place_detached(&nonce, &header, &mut out[start + 5..])
        .map_err(CustomTls13Error::Crypto)?;
    out.extend_from_slice(&tag);
    Ok(())
}

/// Runs a complete in-memory TLS 1.3 handshake between a real `rustls::ClientConnection` and
/// our Option A2 `CustomTls13ServerHandshake`.
pub fn handshake_custom_tls13_in_memory(
    server_cfg: CustomTls13Config,
    client_cfg: Arc<rustls::ClientConfig>,
    server_name: &str,
) -> Result<(rustls::ClientConnection, CustomTls13Established), CustomTls13Error> {
    let sni = rustls_pki_types::ServerName::try_from(server_name.to_owned()).unwrap();
    let mut client = rustls::ClientConnection::new(client_cfg, sni).unwrap();
    let mut server = CustomTls13ServerHandshake::new(server_cfg);

    let mut c2s = Vec::new();
    let mut established = None;

    for _ in 0..8 {
        while client.wants_write() {
            client.write_tls(&mut c2s).unwrap();
        }
        if !c2s.is_empty() {
            server.feed_rx(&c2s);
            c2s.clear();
        }
        if let Some(est) = server.poll()? {
            established = Some(est);
        }
        let s2c = server.take_tx();
        if !s2c.is_empty() {
            let mut slice: &[u8] = &s2c;
            while !slice.is_empty() {
                client.read_tls(&mut slice).unwrap();
                client
                    .process_new_packets()
                    .map_err(|_| CustomTls13Error::DecodeError("client rejected server flight"))?;
            }
        }
        if established.is_some() && !client.is_handshaking() {
            break;
        }
    }

    let est = established.ok_or(CustomTls13Error::UnexpectedMessage(
        "handshake did not complete",
    ))?;
    Ok((client, est))
}
