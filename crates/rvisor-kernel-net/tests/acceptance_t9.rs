#![forbid(unsafe_code)]

//! Permanent acceptance tests for Package T9: TLS 1.3 warden/worker split (Option A2)
//! inside `rvisor-kernel-net::tls`, backed solely by `ring = "0.17"`.
//!
//! Test isolation (shared-machine rules):
//! - Every TCP listener binds `127.0.0.1:0`.
//! - Every temporary directory is keyed by PID + atomic counter and removed on `Drop`.
//! - Every child process (`openssl s_client`) is owned by an RAII `ChildGuard` that kills
//!   and reaps it on `Drop`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ring::aead::{self, AES_128_GCM, AES_256_GCM, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce};
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey as AgreePubKey, X25519};
use ring::digest;
use ring::hkdf::{self, HKDF_SHA256, HKDF_SHA384};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{
    ECDSA_P256_SHA256_ASN1, ECDSA_P256_SHA256_ASN1_SIGNING, ED25519, EcdsaKeyPair, Ed25519KeyPair,
    KeyPair, UnparsedPublicKey as VerifyPubKey,
};

use rvisor_kernel_net::addr::JobId;
use rvisor_kernel_net::tls::{
    COMPACT_ROW_BYTES, CONTENT_TYPE_ALERT, CONTENT_TYPE_APPLICATION_DATA,
    CONTENT_TYPE_CHANGE_CIPHER_SPEC, CONTENT_TYPE_HANDSHAKE, CertId, DecryptedRecord,
    FULL_ROW_BYTES, FreezeHandshakeOutcome, HANDSHAKE_TYPE_KEY_UPDATE, IngressMode,
    IngressTlsRouter, KeyUpdateRequest, PerJobRateLimit, PortTlsPolicy, ProxyV2Tlv,
    RecordLayerError, RemoteSignError, RemoteSigner, SerializableTls13State, SnapshotKind,
    TLS13_SERVER_VERIFY_PREFIX, Tls13CipherSuite, Tls13RecordLayer, Tls13ServerConfig,
    Tls13ServerHandshake, TlsCertChain, TlsConnStatus, TlsConnTable, TlsSignatureScheme,
    UnixSocketRemoteSignerServer, WorkerPrivateKey, WorkerRemoteSigner, compute_tls13_nonce,
    encode_proxy_v2, encode_proxy_v2_tlvs, tcp_read_decrypted_app_data,
};

// ===========================================================================
// Shared-machine RAII guards
// ===========================================================================

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// ===========================================================================
// Self-contained X.509 v3 self-signed certificate builder (using `ring` only)
// ===========================================================================

struct TestCertBundle {
    cert_der: Vec<u8>,
    cert_pem: String,
    public_key_bytes: Vec<u8>,
    scheme: TlsSignatureScheme,
    pkcs8_der: Vec<u8>,
}

impl TestCertBundle {
    fn worker_key(&self) -> WorkerPrivateKey {
        match self.scheme {
            TlsSignatureScheme::Ed25519 => {
                WorkerPrivateKey::from_ed25519_pkcs8(&self.pkcs8_der).unwrap()
            }
            TlsSignatureScheme::EcdsaSecp256r1Sha256 => {
                WorkerPrivateKey::from_ecdsa_p256_pkcs8(&self.pkcs8_der).unwrap()
            }
        }
    }

    fn tls_cert_chain(&self) -> TlsCertChain {
        TlsCertChain {
            cert_chain_der: vec![self.cert_der.clone()],
            signature_scheme: self.scheme,
        }
    }
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + content.len());
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xff) as u8);
    }
    out.extend_from_slice(content);
    out
}

fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x30, &body)
}

fn der_set(items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x31, &body)
}

fn der_bit_string(unused_bits: u8, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + bytes.len());
    body.push(unused_bits);
    body.extend_from_slice(bytes);
    der_tlv(0x03, &body)
}

fn der_oid(encoded: &[u8]) -> Vec<u8> {
    der_tlv(0x06, encoded)
}

fn der_ext(oid: &[u8], critical: bool, value_der: &[u8]) -> Vec<u8> {
    let mut items = vec![der_oid(oid)];
    if critical {
        items.push(der_tlv(0x01, &[0xff]));
    }
    items.push(der_tlv(0x04, value_der));
    der_seq(&items)
}

fn base64_encode_pem(der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < der.len() {
        let b0 = der[i];
        let b1 = if i + 1 < der.len() { der[i + 1] } else { 0 };
        let b2 = if i + 2 < der.len() { der[i + 2] } else { 0 };
        b64.push(TABLE[(b0 >> 2) as usize] as char);
        b64.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < der.len() {
            b64.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            b64.push('=');
        }
        if i + 2 < der.len() {
            b64.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
        i += 3;
    }
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

fn build_x509_v3_self_signed(
    dns_name: &str,
    scheme: TlsSignatureScheme,
    pub_key: &[u8],
    sign_tbs: impl FnOnce(&[u8]) -> Vec<u8>,
) -> (Vec<u8>, String) {
    // OID encodings:
    // Ed25519: 1.3.101.112 -> 2b 65 70
    // ecPublicKey: 1.2.840.10045.2.1 -> 2a 86 48 ce 3d 02 01
    // prime256v1: 1.2.840.10045.3.1.7 -> 2a 86 48 ce 3d 03 01 07
    // ecdsa-with-SHA256: 1.2.840.10045.4.3.2 -> 2a 86 48 ce 3d 04 03 02
    // commonName (2.5.4.3): 55 04 03
    // basicConstraints (2.5.29.19): 55 1d 13
    // keyUsage (2.5.29.15): 55 1d 0f
    // extKeyUsage (2.5.29.37): 55 1d 25
    // id-kp-serverAuth (1.3.6.1.5.5.7.3.1): 2b 06 01 05 05 07 03 01
    // subjectAltName (2.5.29.17): 55 1d 11
    let (sig_alg, spki) = match scheme {
        TlsSignatureScheme::Ed25519 => {
            let alg = der_seq(&[der_oid(&[0x2b, 0x65, 0x70])]);
            let spki = der_seq(&[alg.clone(), der_bit_string(0, pub_key)]);
            (alg, spki)
        }
        TlsSignatureScheme::EcdsaSecp256r1Sha256 => {
            let sig_alg = der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])]);
            let spki_alg = der_seq(&[
                der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
                der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
            ]);
            let spki = der_seq(&[spki_alg, der_bit_string(0, pub_key)]);
            (sig_alg, spki)
        }
    };

    let rng = SystemRandom::new();
    let mut serial = [0u8; 8];
    rng.fill(&mut serial).unwrap();
    serial[0] = (serial[0] & 0x7f) | 0x01; // positive non-zero integer

    let name = der_seq(&[der_set(&[der_seq(&[
        der_oid(&[0x55, 0x04, 0x03]),
        der_tlv(0x0c, dns_name.as_bytes()),
    ])])]);

    let validity = der_seq(&[
        der_tlv(0x17, b"200101000000Z"),
        der_tlv(0x17, b"491231235959Z"),
    ]);

    let bc_ext = der_ext(
        &[0x55, 0x1d, 0x13],
        true,
        &der_seq(&[der_tlv(0x01, &[0xff])]),
    );
    // KeyUsage: digitalSignature (bit 0) + keyCertSign (bit 5) = 0x84, 2 unused bits.
    let ku_ext = der_ext(&[0x55, 0x1d, 0x0f], true, &der_bit_string(2, &[0x84]));
    let eku_ext = der_ext(
        &[0x55, 0x1d, 0x25],
        false,
        &der_seq(&[der_oid(&[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]),
    );
    let san_ext = der_ext(
        &[0x55, 0x1d, 0x11],
        false,
        &der_seq(&[der_tlv(0x82, dns_name.as_bytes())]),
    );
    let extensions = der_tlv(0xa3, &der_seq(&[bc_ext, ku_ext, eku_ext, san_ext]));

    let version = der_tlv(0xa0, &der_tlv(0x02, &[2]));
    let tbs = der_seq(&[
        version,
        der_tlv(0x02, &serial),
        sig_alg.clone(),
        name.clone(),
        validity,
        name,
        spki,
        extensions,
    ]);

    let sig = sign_tbs(&tbs);
    let cert_der = der_seq(&[tbs, sig_alg, der_bit_string(0, &sig)]);
    let cert_pem = base64_encode_pem(&cert_der);
    (cert_der, cert_pem)
}

fn generate_ed25519_cert(dns_name: &str) -> TestCertBundle {
    let rng = SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let kp = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
    let pub_bytes = kp.public_key().as_ref().to_vec();
    let (cert_der, cert_pem) =
        build_x509_v3_self_signed(dns_name, TlsSignatureScheme::Ed25519, &pub_bytes, |tbs| {
            kp.sign(tbs).as_ref().to_vec()
        });
    TestCertBundle {
        cert_der,
        cert_pem,
        public_key_bytes: pub_bytes,
        scheme: TlsSignatureScheme::Ed25519,
        pkcs8_der: doc.as_ref().to_vec(),
    }
}

fn generate_ecdsa_p256_cert(dns_name: &str) -> TestCertBundle {
    let rng = SystemRandom::new();
    let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, doc.as_ref(), &rng).unwrap();
    let pub_bytes = kp.public_key().as_ref().to_vec();
    let (cert_der, cert_pem) = build_x509_v3_self_signed(
        dns_name,
        TlsSignatureScheme::EcdsaSecp256r1Sha256,
        &pub_bytes,
        |tbs| kp.sign(&rng, tbs).unwrap().as_ref().to_vec(),
    );
    TestCertBundle {
        cert_der,
        cert_pem,
        public_key_bytes: pub_bytes,
        scheme: TlsSignatureScheme::EcdsaSecp256r1Sha256,
        pkcs8_der: doc.as_ref().to_vec(),
    }
}

// ===========================================================================
// Minimal RFC 8446 TLS 1.3 test client (backed by `ring`) for deterministic tests
// ===========================================================================

const HELLO_RETRY_REQUEST_RANDOM: [u8; 32] = [
    0xCF, 0x21, 0xAD, 0x74, 0xE5, 0x9A, 0x61, 0x11, 0xBE, 0x1D, 0x8C, 0x02, 0x1E, 0x65, 0xB8, 0x91,
    0xC2, 0xA2, 0x11, 0x16, 0x7A, 0xBB, 0x8C, 0x5E, 0x07, 0x9E, 0x09, 0xE2, 0xC8, 0xA8, 0x33, 0x9C,
];

struct ClientHkdfLen(usize);
impl hkdf::KeyType for ClientHkdfLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn c_aead_alg(suite: Tls13CipherSuite) -> &'static aead::Algorithm {
    match suite {
        Tls13CipherSuite::Aes128GcmSha256 => &AES_128_GCM,
        Tls13CipherSuite::Aes256GcmSha384 => &AES_256_GCM,
        Tls13CipherSuite::ChaCha20Poly1305Sha256 => &CHACHA20_POLY1305,
    }
}

fn c_hkdf_alg(suite: Tls13CipherSuite) -> hkdf::Algorithm {
    match suite {
        Tls13CipherSuite::Aes128GcmSha256 | Tls13CipherSuite::ChaCha20Poly1305Sha256 => HKDF_SHA256,
        Tls13CipherSuite::Aes256GcmSha384 => HKDF_SHA384,
    }
}

fn c_hmac_alg(suite: Tls13CipherSuite) -> hmac::Algorithm {
    match suite {
        Tls13CipherSuite::Aes128GcmSha256 | Tls13CipherSuite::ChaCha20Poly1305Sha256 => {
            hmac::HMAC_SHA256
        }
        Tls13CipherSuite::Aes256GcmSha384 => hmac::HMAC_SHA384,
    }
}

fn c_digest_alg(suite: Tls13CipherSuite) -> &'static digest::Algorithm {
    match suite {
        Tls13CipherSuite::Aes128GcmSha256 | Tls13CipherSuite::ChaCha20Poly1305Sha256 => {
            &digest::SHA256
        }
        Tls13CipherSuite::Aes256GcmSha384 => &digest::SHA384,
    }
}

fn c_hkdf_extract(suite: Tls13CipherSuite, salt: Option<&[u8]>, ikm: &[u8]) -> Vec<u8> {
    let zeros = vec![0u8; suite.hash_len()];
    let key = hmac::Key::new(c_hmac_alg(suite), salt.unwrap_or(&zeros));
    hmac::sign(&key, ikm).as_ref().to_vec()
}

fn c_hkdf_expand_label(
    suite: Tls13CipherSuite,
    secret: &[u8],
    label: &[u8],
    context: &[u8],
    len: usize,
) -> Vec<u8> {
    let mut info = Vec::with_capacity(2 + 1 + 6 + label.len() + 1 + context.len());
    info.extend_from_slice(&(len as u16).to_be_bytes());
    info.push((6 + label.len()) as u8);
    info.extend_from_slice(b"tls13 ");
    info.extend_from_slice(label);
    info.push(context.len() as u8);
    info.extend_from_slice(context);

    let prk = hkdf::Prk::new_less_safe(c_hkdf_alg(suite), secret);
    let mut out = vec![0u8; len];
    prk.expand(&[&info], ClientHkdfLen(len))
        .unwrap()
        .fill(&mut out)
        .unwrap();
    out
}

fn c_derive_key_iv(suite: Tls13CipherSuite, secret: &[u8]) -> (LessSafeKey, [u8; 12]) {
    let key = c_hkdf_expand_label(suite, secret, b"key", &[], suite.key_len());
    let iv_vec = c_hkdf_expand_label(suite, secret, b"iv", &[], 12);
    let mut iv = [0u8; 12];
    iv.copy_from_slice(&iv_vec);
    let cipher = LessSafeKey::new(aead::UnboundKey::new(c_aead_alg(suite), &key).unwrap());
    (cipher, iv)
}

fn c_encrypt_record(
    key: &LessSafeKey,
    iv: &[u8; 12],
    seq: &mut u64,
    inner_type: u8,
    plaintext: &[u8],
) -> Vec<u8> {
    let enc_len = plaintext.len() + 1 + 16;
    let hdr = [
        CONTENT_TYPE_APPLICATION_DATA,
        0x03,
        0x03,
        (enc_len >> 8) as u8,
        (enc_len & 0xff) as u8,
    ];
    let mut payload = Vec::with_capacity(plaintext.len() + 1 + 16);
    payload.extend_from_slice(plaintext);
    payload.push(inner_type);
    let nonce = Nonce::assume_unique_for_key(compute_tls13_nonce(iv, *seq));
    let tag = key
        .seal_in_place_separate_tag(nonce, Aad::from(&hdr), &mut payload)
        .unwrap();
    payload.extend_from_slice(tag.as_ref());
    *seq += 1;

    let mut wire = Vec::with_capacity(5 + payload.len());
    wire.extend_from_slice(&hdr);
    wire.extend_from_slice(&payload);
    wire
}

fn c_decrypt_record(
    key: &LessSafeKey,
    iv: &[u8; 12],
    seq: &mut u64,
    hdr: &[u8; 5],
    ct_and_tag: &mut [u8],
) -> (u8, Vec<u8>) {
    let nonce = Nonce::assume_unique_for_key(compute_tls13_nonce(iv, *seq));
    let plain = key
        .open_in_place(nonce, Aad::from(hdr), ct_and_tag)
        .expect("client AEAD open failed");
    *seq += 1;
    let ct_pos = plain.iter().rposition(|&b| b != 0).expect("inner type");
    (plain[ct_pos], plain[..ct_pos].to_vec())
}

struct TestTls13Client {
    suite: Tls13CipherSuite,
    sni: String,
    expected_cert_der: Vec<u8>,
    expected_pub_key: Vec<u8>,
    expected_scheme: TlsSignatureScheme,
    legacy_session_id: [u8; 32],
    x25519_priv: Option<EphemeralPrivateKey>,
    ch1_msg: Vec<u8>,
    saw_hrr: bool,
    transcript_msgs: Vec<u8>,
    rx_buf: Vec<u8>,
    // Post-handshake app state
    c_app_secret: Vec<u8>,
    s_app_secret: Vec<u8>,
    tx_key: Option<LessSafeKey>,
    tx_iv: [u8; 12],
    tx_seq: u64,
    rx_key: Option<LessSafeKey>,
    rx_iv: [u8; 12],
    rx_seq: u64,
    established: bool,
}

impl TestTls13Client {
    fn new(suite: Tls13CipherSuite, sni: &str, expected: &TestCertBundle) -> Self {
        let rng = SystemRandom::new();
        let mut sid = [0u8; 32];
        rng.fill(&mut sid).unwrap();
        Self {
            suite,
            sni: sni.to_owned(),
            expected_cert_der: expected.cert_der.clone(),
            expected_pub_key: expected.public_key_bytes.clone(),
            expected_scheme: expected.scheme,
            legacy_session_id: sid,
            x25519_priv: None,
            ch1_msg: Vec::new(),
            saw_hrr: false,
            transcript_msgs: Vec::new(),
            rx_buf: Vec::new(),
            c_app_secret: Vec::new(),
            s_app_secret: Vec::new(),
            tx_key: None,
            tx_iv: [0u8; 12],
            tx_seq: 0,
            rx_key: None,
            rx_iv: [0u8; 12],
            rx_seq: 0,
            established: false,
        }
    }

    fn build_client_hello(&mut self, include_x25519_key_share: bool) -> Vec<u8> {
        let rng = SystemRandom::new();
        let mut random = [0u8; 32];
        rng.fill(&mut random).unwrap();

        let mut body = Vec::with_capacity(256);
        body.extend_from_slice(&[0x03, 0x03]); // legacy_version
        body.extend_from_slice(&random);
        body.push(32);
        body.extend_from_slice(&self.legacy_session_id);
        body.extend_from_slice(&2u16.to_be_bytes());
        body.extend_from_slice(&self.suite.wire_id().to_be_bytes());
        body.extend_from_slice(&[1, 0]); // null compression

        let mut exts = Vec::new();
        // SNI
        let name = self.sni.as_bytes();
        let list_len = 1 + 2 + name.len();
        exts.extend_from_slice(&0x0000u16.to_be_bytes());
        exts.extend_from_slice(&((2 + list_len) as u16).to_be_bytes());
        exts.extend_from_slice(&(list_len as u16).to_be_bytes());
        exts.push(0); // host_name
        exts.extend_from_slice(&(name.len() as u16).to_be_bytes());
        exts.extend_from_slice(name);

        // supported_versions = [TLS 1.3]
        exts.extend_from_slice(&0x002bu16.to_be_bytes());
        exts.extend_from_slice(&3u16.to_be_bytes());
        exts.push(2);
        exts.extend_from_slice(&0x0304u16.to_be_bytes());

        // supported_groups = [secp256r1, x25519]
        exts.extend_from_slice(&0x000au16.to_be_bytes());
        exts.extend_from_slice(&6u16.to_be_bytes());
        exts.extend_from_slice(&4u16.to_be_bytes());
        exts.extend_from_slice(&0x0017u16.to_be_bytes());
        exts.extend_from_slice(&0x001du16.to_be_bytes());

        // signature_algorithms = [ed25519, ecdsa_secp256r1_sha256]
        exts.extend_from_slice(&0x000du16.to_be_bytes());
        exts.extend_from_slice(&6u16.to_be_bytes());
        exts.extend_from_slice(&4u16.to_be_bytes());
        exts.extend_from_slice(&TlsSignatureScheme::Ed25519.wire_id().to_be_bytes());
        exts.extend_from_slice(
            &TlsSignatureScheme::EcdsaSecp256r1Sha256
                .wire_id()
                .to_be_bytes(),
        );

        // key_share
        if include_x25519_key_share {
            let priv_k = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
            let pub_k = priv_k.compute_public_key().unwrap();
            let pub_bytes = pub_k.as_ref().to_vec();
            self.x25519_priv = Some(priv_k);
            exts.extend_from_slice(&0x0033u16.to_be_bytes());
            exts.extend_from_slice(&38u16.to_be_bytes());
            exts.extend_from_slice(&36u16.to_be_bytes());
            exts.extend_from_slice(&0x001du16.to_be_bytes());
            exts.extend_from_slice(&32u16.to_be_bytes());
            exts.extend_from_slice(&pub_bytes);
        } else {
            // Empty client_shares (or dummy secp256r1 share) to trigger HelloRetryRequest!
            exts.extend_from_slice(&0x0033u16.to_be_bytes());
            exts.extend_from_slice(&2u16.to_be_bytes());
            exts.extend_from_slice(&0u16.to_be_bytes());
        }

        body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        body.extend_from_slice(&exts);

        let mut hs = Vec::with_capacity(4 + body.len());
        hs.push(1); // ClientHello
        let l = body.len();
        hs.extend_from_slice(&[
            ((l >> 16) & 0xff) as u8,
            ((l >> 8) & 0xff) as u8,
            (l & 0xff) as u8,
        ]);
        hs.extend_from_slice(&body);

        if self.ch1_msg.is_empty() {
            self.ch1_msg = hs.clone();
        }
        if self.saw_hrr {
            self.transcript_msgs.extend_from_slice(&hs);
        } else {
            self.transcript_msgs = hs.clone();
        }

        let mut rec = Vec::with_capacity(5 + hs.len());
        rec.extend_from_slice(&[
            CONTENT_TYPE_HANDSHAKE,
            0x03,
            0x01,
            (hs.len() >> 8) as u8,
            (hs.len() & 0xff) as u8,
        ]);
        rec.extend_from_slice(&hs);
        rec
    }

    /// Processes server handshake flight bytes; returns client flight bytes to transmit
    /// (`ClientHello2` on HRR, or `ClientFinished` when completing handshake).
    fn process_server_flight(&mut self, data: &[u8]) -> Vec<u8> {
        self.rx_buf.extend_from_slice(data);
        let mut out = Vec::new();

        // Read plaintext ServerHello (or HRR)
        let sh_msg = loop {
            assert!(self.rx_buf.len() >= 5, "truncated server record header");
            let rtype = self.rx_buf[0];
            let rlen = u16::from_be_bytes([self.rx_buf[3], self.rx_buf[4]]) as usize;
            assert!(self.rx_buf.len() >= 5 + rlen, "truncated server record");
            let payload: Vec<u8> = self.rx_buf.drain(..5 + rlen).skip(5).collect();
            if rtype == CONTENT_TYPE_CHANGE_CIPHER_SPEC {
                assert_eq!(payload, [1]);
                continue;
            }
            assert_eq!(rtype, CONTENT_TYPE_HANDSHAKE);
            break payload;
        };

        assert_eq!(sh_msg[0], 2, "expected ServerHello");
        let sh_random = &sh_msg[6..38];
        if sh_random == HELLO_RETRY_REQUEST_RANDOM {
            assert!(!self.saw_hrr, "unexpected second HRR");
            self.saw_hrr = true;
            // Drain optional middlebox CCS after HRR
            if self.rx_buf.len() >= 6 && self.rx_buf[0] == CONTENT_TYPE_CHANGE_CIPHER_SPEC {
                let rlen = u16::from_be_bytes([self.rx_buf[3], self.rx_buf[4]]) as usize;
                let _ = self.rx_buf.drain(..5 + rlen);
            }
            // RFC 8446 §4.4.1 synthetic message_hash
            let ch1_hash = digest::digest(c_digest_alg(self.suite), &self.ch1_msg);
            self.transcript_msgs.clear();
            self.transcript_msgs.push(254); // message_hash
            self.transcript_msgs
                .extend_from_slice(&[0, 0, ch1_hash.as_ref().len() as u8]);
            self.transcript_msgs.extend_from_slice(ch1_hash.as_ref());
            self.transcript_msgs.extend_from_slice(&sh_msg);

            // Emit middlebox compat CCS + ClientHello2 with X25519 key share
            out.extend_from_slice(&[CONTENT_TYPE_CHANGE_CIPHER_SPEC, 0x03, 0x03, 0, 1, 1]);
            out.extend_from_slice(&self.build_client_hello(true));
            return out;
        }

        // Parse ServerHello fields to extract server X25519 key_share and selected cipher suite.
        let sid_len = sh_msg[38] as usize;
        assert_eq!(&sh_msg[39..39 + sid_len], &self.legacy_session_id);
        let mut pos = 39 + sid_len;
        let selected_suite = u16::from_be_bytes([sh_msg[pos], sh_msg[pos + 1]]);
        assert_eq!(selected_suite, self.suite.wire_id());
        pos += 3; // suite + compression
        let exts_len = u16::from_be_bytes([sh_msg[pos], sh_msg[pos + 1]]) as usize;
        pos += 2;
        let mut ext_slice = &sh_msg[pos..pos + exts_len];
        let mut server_x25519 = None;
        while !ext_slice.is_empty() {
            let et = u16::from_be_bytes([ext_slice[0], ext_slice[1]]);
            let el = u16::from_be_bytes([ext_slice[2], ext_slice[3]]) as usize;
            let body = &ext_slice[4..4 + el];
            ext_slice = &ext_slice[4 + el..];
            if et == 0x0033 {
                assert_eq!(u16::from_be_bytes([body[0], body[1]]), 0x001d);
                assert_eq!(u16::from_be_bytes([body[2], body[3]]), 32);
                server_x25519 = Some(&body[4..36]);
            }
        }
        let server_pub = server_x25519.expect("server X25519 key share");

        self.transcript_msgs.extend_from_slice(&sh_msg);
        let hash_ch_sh = digest::digest(c_digest_alg(self.suite), &self.transcript_msgs);

        let priv_k = self.x25519_priv.take().expect("client x25519 priv");
        let shared =
            agreement::agree_ephemeral(priv_k, &AgreePubKey::new(&X25519, server_pub), |km| {
                km.to_vec()
            })
            .unwrap();

        let hlen = self.suite.hash_len();
        let zeros = vec![0u8; hlen];
        let empty_hash = digest::digest(c_digest_alg(self.suite), &[]);
        let early = c_hkdf_extract(self.suite, None, &zeros);
        let derived_early =
            c_hkdf_expand_label(self.suite, &early, b"derived", empty_hash.as_ref(), hlen);
        let hs_secret = c_hkdf_extract(self.suite, Some(&derived_early), &shared);
        let c_hs_sec = c_hkdf_expand_label(
            self.suite,
            &hs_secret,
            b"c hs traffic",
            hash_ch_sh.as_ref(),
            hlen,
        );
        let s_hs_sec = c_hkdf_expand_label(
            self.suite,
            &hs_secret,
            b"s hs traffic",
            hash_ch_sh.as_ref(),
            hlen,
        );
        let derived_hs = c_hkdf_expand_label(
            self.suite,
            &hs_secret,
            b"derived",
            empty_hash.as_ref(),
            hlen,
        );
        let master = c_hkdf_extract(self.suite, Some(&derived_hs), &zeros);

        let (s_hs_key, s_hs_iv) = c_derive_key_iv(self.suite, &s_hs_sec);
        let mut s_hs_seq = 0u64;

        // Decrypt server encrypted handshake flight
        let mut hs_plain = Vec::new();
        while self.rx_buf.len() >= 5 {
            let hdr: [u8; 5] = self.rx_buf[..5].try_into().unwrap();
            let rlen = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
            if self.rx_buf.len() < 5 + rlen {
                break;
            }
            let mut rec: Vec<u8> = self.rx_buf.drain(..5 + rlen).collect();
            if hdr[0] == CONTENT_TYPE_CHANGE_CIPHER_SPEC {
                assert_eq!(rec[5..], [1]);
                continue;
            }
            assert_eq!(hdr[0], CONTENT_TYPE_APPLICATION_DATA);
            let (inner_type, content) =
                c_decrypt_record(&s_hs_key, &s_hs_iv, &mut s_hs_seq, &hdr, &mut rec[5..]);
            assert_eq!(inner_type, CONTENT_TYPE_HANDSHAKE);
            hs_plain.extend_from_slice(&content);
        }

        // Parse EncryptedExtensions, Certificate, CertificateVerify, ServerFinished
        let mut cur = hs_plain.as_slice();
        let mut got_ee = false;
        let mut got_cert = false;
        let mut got_cv = false;
        let mut got_sf = false;

        while !cur.is_empty() {
            let mtype = cur[0];
            let mlen = u32::from_be_bytes([0, cur[1], cur[2], cur[3]]) as usize;
            let full_msg = &cur[..4 + mlen];
            let body = &cur[4..4 + mlen];
            cur = &cur[4 + mlen..];

            match mtype {
                8 => {
                    got_ee = true;
                    self.transcript_msgs.extend_from_slice(full_msg);
                }
                11 => {
                    got_cert = true;
                    // Verify leaf cert matches expected DER
                    let ctx_len = body[0] as usize;
                    assert_eq!(ctx_len, 0);
                    let cert_len = u32::from_be_bytes([0, body[4], body[5], body[6]]) as usize;
                    assert_eq!(&body[7..7 + cert_len], self.expected_cert_der.as_slice());
                    self.transcript_msgs.extend_from_slice(full_msg);
                }
                15 => {
                    got_cv = true;
                    let scheme = u16::from_be_bytes([body[0], body[1]]);
                    assert_eq!(scheme, self.expected_scheme.wire_id());
                    let slen = u16::from_be_bytes([body[2], body[3]]) as usize;
                    let sig = &body[4..4 + slen];

                    // Cryptographically verify CertificateVerify signature!
                    let hash_up_to_cert =
                        digest::digest(c_digest_alg(self.suite), &self.transcript_msgs);
                    let mut verify_msg = Vec::with_capacity(98 + hlen);
                    verify_msg.extend_from_slice(&TLS13_SERVER_VERIFY_PREFIX);
                    verify_msg.extend_from_slice(hash_up_to_cert.as_ref());
                    match self.expected_scheme {
                        TlsSignatureScheme::Ed25519 => {
                            VerifyPubKey::new(&ED25519, &self.expected_pub_key)
                                .verify(&verify_msg, sig)
                                .expect("Ed25519 CertificateVerify failed");
                        }
                        TlsSignatureScheme::EcdsaSecp256r1Sha256 => {
                            VerifyPubKey::new(&ECDSA_P256_SHA256_ASN1, &self.expected_pub_key)
                                .verify(&verify_msg, sig)
                                .expect("ECDSA P-256 CertificateVerify failed");
                        }
                    }
                    self.transcript_msgs.extend_from_slice(full_msg);
                }
                20 => {
                    got_sf = true;
                    let hash_up_to_cv =
                        digest::digest(c_digest_alg(self.suite), &self.transcript_msgs);
                    let fin_key =
                        c_hkdf_expand_label(self.suite, &s_hs_sec, b"finished", &[], hlen);
                    let hkey = hmac::Key::new(c_hmac_alg(self.suite), &fin_key);
                    hmac::verify(&hkey, hash_up_to_cv.as_ref(), body)
                        .expect("ServerFinished MAC verification failed");
                    self.transcript_msgs.extend_from_slice(full_msg);
                }
                other => panic!("unexpected handshake message type {other}"),
            }
        }
        assert!(got_ee && got_cert && got_cv && got_sf);

        let hash_sf = digest::digest(c_digest_alg(self.suite), &self.transcript_msgs);
        self.c_app_secret =
            c_hkdf_expand_label(self.suite, &master, b"c ap traffic", hash_sf.as_ref(), hlen);
        self.s_app_secret =
            c_hkdf_expand_label(self.suite, &master, b"s ap traffic", hash_sf.as_ref(), hlen);
        let (tx_k, tx_iv) = c_derive_key_iv(self.suite, &self.c_app_secret);
        let (rx_k, rx_iv) = c_derive_key_iv(self.suite, &self.s_app_secret);
        self.tx_key = Some(tx_k);
        self.tx_iv = tx_iv;
        self.tx_seq = 0;
        self.rx_key = Some(rx_k);
        self.rx_iv = rx_iv;
        self.rx_seq = 0;

        // Emit Client Finished encrypted under c_hs_sec
        let c_fin_key = c_hkdf_expand_label(self.suite, &c_hs_sec, b"finished", &[], hlen);
        let c_hkey = hmac::Key::new(c_hmac_alg(self.suite), &c_fin_key);
        let c_mac = hmac::sign(&c_hkey, hash_sf.as_ref());
        let mut cf_msg = Vec::with_capacity(4 + hlen);
        cf_msg.extend_from_slice(&[20, 0, 0, hlen as u8]);
        cf_msg.extend_from_slice(c_mac.as_ref());

        let (c_hs_key, c_hs_iv) = c_derive_key_iv(self.suite, &c_hs_sec);
        let mut c_hs_seq = 0u64;
        if !self.saw_hrr {
            out.extend_from_slice(&[CONTENT_TYPE_CHANGE_CIPHER_SPEC, 0x03, 0x03, 0, 1, 1]);
        }
        out.extend_from_slice(&c_encrypt_record(
            &c_hs_key,
            &c_hs_iv,
            &mut c_hs_seq,
            CONTENT_TYPE_HANDSHAKE,
            &cf_msg,
        ));
        self.established = true;
        out
    }

    fn encrypt_app(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let key = self.tx_key.as_ref().unwrap();
        c_encrypt_record(
            key,
            &self.tx_iv,
            &mut self.tx_seq,
            CONTENT_TYPE_APPLICATION_DATA,
            plaintext,
        )
    }

    fn initiate_key_update(&mut self, req: KeyUpdateRequest) -> Vec<u8> {
        let msg = [HANDSHAKE_TYPE_KEY_UPDATE, 0, 0, 1, req as u8];
        let wire = c_encrypt_record(
            self.tx_key.as_ref().unwrap(),
            &self.tx_iv,
            &mut self.tx_seq,
            CONTENT_TYPE_HANDSHAKE,
            &msg,
        );
        self.c_app_secret = c_hkdf_expand_label(
            self.suite,
            &self.c_app_secret,
            b"traffic upd",
            &[],
            self.suite.hash_len(),
        );
        let (tx_k, tx_iv) = c_derive_key_iv(self.suite, &self.c_app_secret);
        self.tx_key = Some(tx_k);
        self.tx_iv = tx_iv;
        self.tx_seq = 0;
        wire
    }

    /// Feeds encrypted server bytes; processes `KeyUpdate` (returning optional response record)
    /// and collects all decrypted ApplicationData bytes.
    fn decrypt_server_bytes(&mut self, data: &[u8]) -> (Vec<u8>, Vec<u8>) {
        self.rx_buf.extend_from_slice(data);
        let mut app_plain = Vec::new();
        let mut ku_responses = Vec::new();

        while self.rx_buf.len() >= 5 {
            let hdr: [u8; 5] = self.rx_buf[..5].try_into().unwrap();
            let rlen = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
            if self.rx_buf.len() < 5 + rlen {
                break;
            }
            let mut rec: Vec<u8> = self.rx_buf.drain(..5 + rlen).collect();
            let (inner_type, content) = c_decrypt_record(
                self.rx_key.as_ref().unwrap(),
                &self.rx_iv,
                &mut self.rx_seq,
                &hdr,
                &mut rec[5..],
            );
            match inner_type {
                CONTENT_TYPE_APPLICATION_DATA => app_plain.extend_from_slice(&content),
                CONTENT_TYPE_HANDSHAKE => {
                    assert_eq!(content.len(), 5);
                    assert_eq!(content[0], HANDSHAKE_TYPE_KEY_UPDATE);
                    let req = KeyUpdateRequest::from_u8(content[4]).unwrap();
                    self.s_app_secret = c_hkdf_expand_label(
                        self.suite,
                        &self.s_app_secret,
                        b"traffic upd",
                        &[],
                        self.suite.hash_len(),
                    );
                    let (rx_k, rx_iv) = c_derive_key_iv(self.suite, &self.s_app_secret);
                    self.rx_key = Some(rx_k);
                    self.rx_iv = rx_iv;
                    self.rx_seq = 0;
                    if req == KeyUpdateRequest::UpdateRequested {
                        ku_responses.extend_from_slice(
                            &self.initiate_key_update(KeyUpdateRequest::UpdateNotRequested),
                        );
                    }
                }
                CONTENT_TYPE_ALERT => {
                    assert_eq!(content, [1, 0]); // close_notify
                }
                other => panic!("unexpected server inner type {other}"),
            }
        }
        (app_plain, ku_responses)
    }
}

fn handshake_in_memory(
    srv_cfg: Tls13ServerConfig,
    suite: Tls13CipherSuite,
    sni: &str,
    cert: &TestCertBundle,
    trigger_hrr: bool,
) -> (TestTls13Client, Tls13RecordLayer, Option<String>) {
    let mut client = TestTls13Client::new(suite, sni, cert);
    let mut server = Tls13ServerHandshake::new(srv_cfg);

    let ch = client.build_client_hello(!trigger_hrr);
    server.feed_rx(&ch);
    assert!(server.poll().unwrap().is_none());
    let s1 = server.take_tx();

    let c2 = client.process_server_flight(&s1);
    server.feed_rx(&c2);

    if trigger_hrr {
        assert!(client.saw_hrr);
        assert!(server.poll().unwrap().is_none());
        let s2 = server.take_tx();
        let c3 = client.process_server_flight(&s2);
        server.feed_rx(&c3);
    }

    let est = server.poll().unwrap().expect("handshake completed");
    assert!(!server.has_pending_tx());
    assert_eq!(est.suite, suite);
    assert_eq!(est.record_layer.write_seq(), 0); // zero NewSessionTicket records!
    assert_eq!(est.record_layer.read_seq(), 0);
    (client, est.record_layer, est.server_name)
}

// ===========================================================================
// 1. All 3 cipher suites x Ed25519 & ECDSA P-256 x In-proc & UDS IPC
// ===========================================================================

#[test]
fn t9_full_handshake_and_bidirectional_io_all_suites_keys_and_transports() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit {
        burst: 128,
        per_second: 1000.0,
        max_queue_depth: 128,
    });
    let uds = UnixSocketRemoteSignerServer::start_in_temp_dir(Arc::clone(&worker))
        .expect("start UDS remote signer");

    let ed_cert = generate_ed25519_cert("ed25519.sandbox.test");
    let p256_cert = generate_ecdsa_p256_cert("p256.sandbox.test");
    let job_ed = JobId::new(1, 101);
    let job_p256 = JobId::new(1, 102);
    worker.register_key(job_ed, CertId(1), ed_cert.worker_key());
    worker.register_key(job_p256, CertId(2), p256_cert.worker_key());

    let suites = [
        Tls13CipherSuite::Aes128GcmSha256,
        Tls13CipherSuite::Aes256GcmSha384,
        Tls13CipherSuite::ChaCha20Poly1305Sha256,
    ];

    let mut expected_signs = 0u64;

    for (job, cert_id, cert, sni) in [
        (job_ed, CertId(1), &ed_cert, "ed25519.sandbox.test"),
        (job_p256, CertId(2), &p256_cert, "p256.sandbox.test"),
    ] {
        for use_uds in [false, true] {
            let signer: Arc<dyn RemoteSigner> = if use_uds {
                Arc::new(uds.connect_client().expect("connect UDS client"))
            } else {
                Arc::clone(&worker) as Arc<dyn RemoteSigner>
            };

            for &suite in &suites {
                let srv_cfg = Tls13ServerConfig::new(
                    job,
                    cert_id,
                    cert.scheme,
                    vec![cert.cert_der.clone()],
                    Arc::clone(&signer),
                )
                .with_cipher_suites(vec![suite]);

                let (mut client, mut server, got_sni) =
                    handshake_in_memory(srv_cfg, suite, sni, cert, false);
                expected_signs += 1;
                assert_eq!(worker.signed_count(), expected_signs);
                assert_eq!(got_sni.as_deref(), Some(sni));

                // Bidirectional encrypted I/O
                let c_wire = client.encrypt_app(b"hello-from-client");
                server.push_rx_ciphertext(&c_wire);
                assert_eq!(
                    server.try_decrypt_next().unwrap(),
                    Some(DecryptedRecord::ApplicationData(
                        b"hello-from-client".to_vec()
                    ))
                );

                let s_wire = server.encrypt_app_data(b"hello-from-warden").unwrap();
                let (plain, ku_resp) = client.decrypt_server_bytes(&s_wire);
                assert!(ku_resp.is_empty());
                assert_eq!(plain, b"hello-from-warden");

                // Clean close_notify
                let close_wire = server.encrypt_close_notify().unwrap();
                let (c_plain, _) = client.decrypt_server_bytes(&close_wire);
                assert!(c_plain.is_empty());
                assert_eq!(server.status(), TlsConnStatus::Closed);
                assert_eq!(
                    server.encrypt_app_data(b"after-close"),
                    Err(RecordLayerError::ConnectionClosed)
                );
            }
        }
    }
}

// ===========================================================================
// 2. HelloRetryRequest + Pipelined [Finished][KeyUpdate][AppData][partial]
// ===========================================================================

#[test]
fn t9_hello_retry_request_and_pipelined_finished_keyupdate_partial_record() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
    let cert = generate_ed25519_cert("hrr-pipe.sandbox.test");
    let job = JobId::new(2, 200);
    worker.register_key(job, CertId(10), cert.worker_key());

    // 2a: HelloRetryRequest across SHA-256 and SHA-384 suites
    for suite in [
        Tls13CipherSuite::Aes128GcmSha256,
        Tls13CipherSuite::Aes256GcmSha384,
    ] {
        let cfg = Tls13ServerConfig::new(
            job,
            CertId(10),
            cert.scheme,
            vec![cert.cert_der.clone()],
            Arc::clone(&worker) as Arc<dyn RemoteSigner>,
        )
        .with_cipher_suites(vec![suite]);

        let (mut client, mut server, sni) =
            handshake_in_memory(cfg, suite, "hrr-pipe.sandbox.test", &cert, true);
        assert!(client.saw_hrr);
        assert_eq!(sni.as_deref(), Some("hrr-pipe.sandbox.test"));

        let wire = client.encrypt_app(b"after-hrr-ok");
        server.push_rx_ciphertext(&wire);
        assert_eq!(
            server.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::ApplicationData(b"after-hrr-ok".to_vec()))
        );
    }

    // 2b: Pipelined [ClientFinished][KeyUpdate(UpdateRequested)][AppData1][partial AppData2]
    let suite = Tls13CipherSuite::Aes128GcmSha256;
    let cfg = Tls13ServerConfig::new(
        job,
        CertId(10),
        cert.scheme,
        vec![cert.cert_der.clone()],
        Arc::clone(&worker) as Arc<dyn RemoteSigner>,
    );
    let mut client = TestTls13Client::new(suite, "hrr-pipe.sandbox.test", &cert);
    let mut hs = Tls13ServerHandshake::new(cfg);

    let ch = client.build_client_hello(true);
    hs.feed_rx(&ch);
    assert!(hs.poll().unwrap().is_none());
    let s_flight = hs.take_tx();

    // Client produces Finished + immediately pipelines KeyUpdate + AppData1 + partial AppData2!
    let mut burst = client.process_server_flight(&s_flight);
    burst.extend_from_slice(&client.initiate_key_update(KeyUpdateRequest::UpdateRequested));
    let app1 = client.encrypt_app(b"pipelined-gen1-msg1");
    let app2 = client.encrypt_app(b"pipelined-gen1-msg2-split-across-move");
    burst.extend_from_slice(&app1);
    burst.extend_from_slice(&app2[..9]);

    hs.feed_rx(&burst);
    let mut layer = hs
        .poll()
        .unwrap()
        .expect("handshake completes on Finished")
        .record_layer;
    assert_eq!(layer.read_seq(), 0);
    assert_eq!(layer.write_seq(), 0);

    // Record 1: pipelined KeyUpdate(UpdateRequested)
    let ku_resp = match layer.try_decrypt_next().unwrap() {
        Some(DecryptedRecord::KeyUpdatedRxAndTx { response_record }) => response_record,
        other => panic!("expected KeyUpdatedRxAndTx, got {other:?}"),
    };
    let (plain, resp2) = client.decrypt_server_bytes(&ku_resp);
    assert!(plain.is_empty() && resp2.is_empty());

    // Record 2: pipelined AppData1 under gen-1 key
    assert_eq!(
        layer.try_decrypt_next().unwrap(),
        Some(DecryptedRecord::ApplicationData(
            b"pipelined-gen1-msg1".to_vec()
        ))
    );

    // Record 3: only 9 bytes buffered -> returns Ok(None) cleanly
    assert_eq!(layer.try_decrypt_next().unwrap(), None);

    // Live-migrate mid-partial-record carrying the exact 9 leftover ciphertext bytes!
    let snap = layer.snapshot(SnapshotKind::Transient);
    let encoded_compact = snap.encode_compact(SnapshotKind::Transient);
    let leftover = layer.take_buffered_rx_ciphertext();
    assert_eq!(leftover, app2[..9]);
    drop(layer);

    let mut restored = Tls13RecordLayer::from_state_lazy(
        SerializableTls13State::decode_compact(&encoded_compact).unwrap(),
    )
    .unwrap();
    restored.push_rx_ciphertext(&leftover);
    restored.push_rx_ciphertext(&app2[9..]);
    assert_eq!(
        restored.try_decrypt_next().unwrap(),
        Some(DecryptedRecord::ApplicationData(
            b"pipelined-gen1-msg2-split-across-move".to_vec()
        ))
    );
}

// ===========================================================================
// 3. KeyUpdate (UpdateNotRequested & UpdateRequested) before & after migration
// ===========================================================================

#[test]
fn t9_key_update_both_modes_before_and_after_transient_migration() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
    let cert = generate_ecdsa_p256_cert("keyupdate.sandbox.test");
    let job = JobId::new(3, 300);
    worker.register_key(job, CertId(3), cert.worker_key());

    for suite in [
        Tls13CipherSuite::Aes128GcmSha256,
        Tls13CipherSuite::Aes256GcmSha384,
        Tls13CipherSuite::ChaCha20Poly1305Sha256,
    ] {
        let cfg = Tls13ServerConfig::new(
            job,
            CertId(3),
            cert.scheme,
            vec![cert.cert_der.clone()],
            Arc::clone(&worker) as Arc<dyn RemoteSigner>,
        )
        .with_cipher_suites(vec![suite]);

        let (mut client, mut server, _) =
            handshake_in_memory(cfg, suite, "keyupdate.sandbox.test", &cert, false);

        // Pre-migration client-initiated KeyUpdate(UpdateNotRequested)
        let ku_nr = client.initiate_key_update(KeyUpdateRequest::UpdateNotRequested);
        server.push_rx_ciphertext(&ku_nr);
        assert_eq!(
            server.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::KeyUpdatedRxOnly)
        );
        assert_eq!(server.read_seq(), 0);
        assert_eq!(server.key_update_generation(), 1);

        let w = client.encrypt_app(b"pre-move-rx-ratcheted");
        server.push_rx_ciphertext(&w);
        assert_eq!(
            server.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::ApplicationData(
                b"pre-move-rx-ratcheted".to_vec()
            ))
        );

        // Transient snapshot via 120-byte compact row -> drop old warden -> restore!
        let compact = server
            .snapshot(SnapshotKind::Transient)
            .encode_compact(SnapshotKind::Transient);
        assert_eq!(compact.len(), COMPACT_ROW_BYTES);
        drop(server);

        let mut restored = Tls13RecordLayer::from_state_lazy(
            SerializableTls13State::decode_compact(&compact).unwrap(),
        )
        .unwrap();
        assert_eq!(restored.key_update_generation(), 1);

        // Post-migration server-initiated KeyUpdate(UpdateRequested)
        let srv_ku = restored
            .initiate_key_update(KeyUpdateRequest::UpdateRequested)
            .unwrap();
        assert_eq!(restored.write_seq(), 0);
        let s_app = restored.encrypt_app_data(b"post-move-gen2-s2c").unwrap();

        let mut combined = srv_ku;
        combined.extend_from_slice(&s_app);
        let (plain, client_ku_reply) = client.decrypt_server_bytes(&combined);
        assert_eq!(plain, b"post-move-gen2-s2c");
        assert!(!client_ku_reply.is_empty());

        // Deliver client's KeyUpdate(UpdateNotRequested) reply + gen-2 client app data
        restored.push_rx_ciphertext(&client_ku_reply);
        assert_eq!(
            restored.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::KeyUpdatedRxOnly)
        );
        let c_app2 = client.encrypt_app(b"post-move-gen2-c2s");
        restored.push_rx_ciphertext(&c_app2);
        assert_eq!(
            restored.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::ApplicationData(
                b"post-move-gen2-c2s".to_vec()
            ))
        );

        // Second migration via 216-byte full row -> client-initiated KeyUpdate(UpdateRequested)
        let full = restored
            .snapshot(SnapshotKind::Transient)
            .encode_full(SnapshotKind::Transient);
        assert_eq!(full.len(), FULL_ROW_BYTES);
        drop(restored);

        let mut restored2 =
            Tls13RecordLayer::from_state_lazy(SerializableTls13State::decode_full(&full).unwrap())
                .unwrap();
        let ku_req = client.initiate_key_update(KeyUpdateRequest::UpdateRequested);
        restored2.push_rx_ciphertext(&ku_req);
        let srv_reply = match restored2.try_decrypt_next().unwrap() {
            Some(DecryptedRecord::KeyUpdatedRxAndTx { response_record }) => response_record,
            other => panic!("expected KeyUpdatedRxAndTx, got {other:?}"),
        };
        let (p, r) = client.decrypt_server_bytes(&srv_reply);
        assert!(p.is_empty() && r.is_empty());

        let final_s2c = restored2.encrypt_app_data(b"post-move2-gen3").unwrap();
        let (p2, _) = client.decrypt_server_bytes(&final_s2c);
        assert_eq!(p2, b"post-move2-gen3");
    }
}

// ===========================================================================
// 4. Live migration, blue-green standby guard (S:D11.1), & lazy TlsConnTable
// ===========================================================================

#[test]
fn t9_live_migration_blue_green_standby_guard_and_lazy_conn_table() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit {
        burst: 128,
        per_second: 1000.0,
        max_queue_depth: 128,
    });
    let cert = generate_ed25519_cert("bluegreen.sandbox.test");
    let job = JobId::new(4, 400);
    worker.register_key(job, CertId(1), cert.worker_key());

    let cfg = Tls13ServerConfig::new(
        job,
        CertId(1),
        cert.scheme,
        vec![cert.cert_der.clone()],
        Arc::clone(&worker) as Arc<dyn RemoteSigner>,
    );

    // 4a: Single-connection blue-green standby abort -> old warden resumes with zero nonce reuse
    let (mut client, mut old_warden, _) = handshake_in_memory(
        cfg.clone(),
        Tls13CipherSuite::Aes128GcmSha256,
        "bluegreen.sandbox.test",
        &cert,
        false,
    );

    let r1 = old_warden.encrypt_app_data(b"pre-upgrade-1").unwrap();
    assert_eq!(client.decrypt_server_bytes(&r1).0, b"pre-upgrade-1");
    assert_eq!(old_warden.write_seq(), 1);

    let snap_abort = old_warden
        .snapshot(SnapshotKind::Transient)
        .encode_full(SnapshotKind::Transient);
    let mut standby_aborted = Tls13RecordLayer::from_state_standby(
        SerializableTls13State::decode_full(&snap_abort).unwrap(),
    )
    .unwrap();
    assert!(standby_aborted.is_standby());
    assert!(!standby_aborted.is_aead_expanded());

    // Standby MUST refuse every encrypt/decrypt/KeyUpdate call prior to commit_standby()!
    assert_eq!(
        standby_aborted.encrypt_app_data(b"illegal-standby-send"),
        Err(RecordLayerError::StandbyNotCommitted)
    );
    assert_eq!(
        standby_aborted.initiate_key_update(KeyUpdateRequest::UpdateNotRequested),
        Err(RecordLayerError::StandbyNotCommitted)
    );
    assert_eq!(
        standby_aborted.try_decrypt_next(),
        Err(RecordLayerError::StandbyNotCommitted)
    );
    assert_eq!(standby_aborted.write_seq(), 1);
    assert!(!standby_aborted.is_aead_expanded());

    // Upgrade aborted: drop standby without committing; old warden continues cleanly!
    drop(standby_aborted);
    let r2 = old_warden
        .encrypt_app_data(b"after-aborted-standby")
        .unwrap();
    assert_eq!(client.decrypt_server_bytes(&r2).0, b"after-aborted-standby");
    assert_eq!(old_warden.write_seq(), 2);

    // 4b: TlsConnTable lazy AEAD expansion across 64 connections + blue-green commit!
    let mut old_table = TlsConnTable::with_capacity(64);
    let live_id = old_table.insert_record_layer(old_warden);

    // Populate 63 additional active connections in the table.
    let mut dummy_ids = Vec::with_capacity(63);
    for i in 0..63u8 {
        let mut s_buf = [0u8; 32];
        s_buf[0] = i.wrapping_add(1);
        s_buf[31] = 0xAA;
        let sec = rvisor_kernel_net::tls::SecretBuf::from_slice(&s_buf);
        let st = SerializableTls13State::from_traffic_secrets(
            Tls13CipherSuite::Aes128GcmSha256,
            &sec,
            &sec,
            u64::from(i),
            u64::from(i) * 2,
        );
        dummy_ids.push(old_table.insert_state(st, false).unwrap());
    }
    assert_eq!(old_table.len(), 64);

    // Export BOTH full (216 B) and compact (120 B) transient table snapshots and retire old warden!
    let snap_full = old_table.snapshot_full(SnapshotKind::Transient);
    let snap_compact = old_table.snapshot_compact(SnapshotKind::Transient);
    drop(old_table);

    // Verify compact-lazy restore expands 0 ciphers and blocks until commit.
    let mut standby_compact = TlsConnTable::restore_compact_lazy(&snap_compact, true).unwrap();
    assert_eq!(standby_compact.len(), 64);
    assert_eq!(standby_compact.expanded_cipher_count(), 0);
    assert_eq!(
        standby_compact.encrypt_app_data(live_id, b"blocked"),
        Err(RecordLayerError::StandbyNotCommitted)
    );
    assert_eq!(standby_compact.expanded_cipher_count(), 0);
    drop(standby_compact);

    // Restore full-lazy in standby mode -> commit -> interact with live_id ONLY!
    let mut new_table = TlsConnTable::restore_full_lazy(&snap_full, true).unwrap();
    assert_eq!(new_table.len(), 64);
    assert_eq!(new_table.expanded_cipher_count(), 0);
    assert_eq!(new_table.is_standby(live_id), Some(true));
    assert_eq!(
        new_table.encrypt_app_data(live_id, b"still-standby"),
        Err(RecordLayerError::StandbyNotCommitted)
    );

    // Commit blue-green handover!
    new_table.commit_standby_all();
    assert_eq!(new_table.is_standby(live_id), Some(false));
    assert_eq!(new_table.expanded_cipher_count(), 0);

    // Traffic on `live_id` lazily expands ONLY `live_id` (1 of 64 connections)!
    let r3 = new_table
        .encrypt_app_data(live_id, b"post-commit-from-table")
        .unwrap();
    assert_eq!(new_table.expanded_cipher_count(), 1);
    assert_eq!(
        client.decrypt_server_bytes(&r3).0,
        b"post-commit-from-table"
    );

    let c_msg = client.encrypt_app(b"client-to-new-table");
    new_table.push_rx_ciphertext(live_id, &c_msg).unwrap();
    assert_eq!(
        new_table.try_decrypt_next(live_id).unwrap(),
        Some(DecryptedRecord::ApplicationData(
            b"client-to-new-table".to_vec()
        ))
    );
    assert_eq!(new_table.expanded_cipher_count(), 1);

    // Touching one other slot expands only that second slot.
    let _ = new_table
        .encrypt_app_data(dummy_ids[10], b"wake-one")
        .unwrap();
    assert_eq!(new_table.expanded_cipher_count(), 2);
}

// ===========================================================================
// 5. Durable snapshot strips/zeroes all secrets and blocks dual clones
// ===========================================================================

#[test]
fn t9_durable_snapshot_strips_zeroes_secrets_and_blocks_dual_clones() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
    let cert = generate_ed25519_cert("durable.sandbox.test");
    let job = JobId::new(5, 500);
    worker.register_key(job, CertId(1), cert.worker_key());

    let cfg = Tls13ServerConfig::new(
        job,
        CertId(1),
        cert.scheme,
        vec![cert.cert_der.clone()],
        Arc::clone(&worker) as Arc<dyn RemoteSigner>,
    );
    let (_client, live_layer, _) = handshake_in_memory(
        cfg,
        Tls13CipherSuite::Aes256GcmSha384,
        "durable.sandbox.test",
        &cert,
        false,
    );

    let transient = live_layer.snapshot(SnapshotKind::Transient);
    assert_eq!(transient.status, TlsConnStatus::Active as u8);
    assert!(transient.client_app_traffic_secret.iter().any(|&b| b != 0));
    assert!(transient.server_app_traffic_secret.iter().any(|&b| b != 0));

    // Debug formatting must never leak secret bytes.
    let dbg = format!("{transient:?}");
    assert!(dbg.contains("[REDACTED]"));

    let mut table = TlsConnTable::new();
    let cid = table.insert_record_layer(live_layer);
    let durable_full = table.snapshot_full(SnapshotKind::Durable);
    let durable_compact = table.snapshot_compact(SnapshotKind::Durable);
    assert!(format!("{durable_full:?}").contains("[REDACTED]"));
    assert!(format!("{durable_compact:?}").contains("[REDACTED]"));

    let (_, dur_full_row, dur_full_leftover) = &durable_full.entries[0];
    let (_, dur_compact_row, dur_compact_leftover) = &durable_compact.entries[0];
    assert!(dur_full_leftover.is_empty());
    assert!(dur_compact_leftover.is_empty());

    // Assert NO 8-byte substring of ANY live secret appears anywhere in durable bytes!
    for secret_slice in [
        &transient.client_app_traffic_secret[..48],
        &transient.server_app_traffic_secret[..48],
        &transient.rx_key[..32],
        &transient.tx_key[..32],
        &transient.rx_iv[..12],
        &transient.tx_iv[..12],
    ] {
        for needle in secret_slice.windows(8) {
            assert!(
                !dur_full_row.windows(8).any(|w| w == needle),
                "durable full row leaked secret bytes!"
            );
            assert!(
                !dur_compact_row.windows(8).any(|w| w == needle),
                "durable compact row leaked secret bytes!"
            );
        }
    }

    // Resume the SAME durable snapshot TWICE into two independent clones -> BOTH MUST return Reset!
    let mut clone1 = TlsConnTable::restore_full_lazy(&durable_full, false).unwrap();
    let mut clone2 = TlsConnTable::restore_compact_lazy(&durable_compact, false).unwrap();

    assert_eq!(
        clone1.get_state(cid).unwrap().status,
        TlsConnStatus::Reset as u8
    );
    assert_eq!(
        clone2.get_state(cid).unwrap().status,
        TlsConnStatus::Reset as u8
    );
    assert_eq!(
        clone1.encrypt_app_data(cid, b"clone-1-must-fail"),
        Err(RecordLayerError::ConnectionReset)
    );
    assert_eq!(
        clone2.encrypt_app_data(cid, b"clone-2-must-fail"),
        Err(RecordLayerError::ConnectionReset)
    );
    assert_eq!(
        clone1.try_decrypt_next(cid),
        Err(RecordLayerError::ConnectionReset)
    );
    assert_eq!(
        clone2.try_decrypt_next(cid),
        Err(RecordLayerError::ConnectionReset)
    );
    assert_eq!(
        clone1.initiate_key_update(cid, KeyUpdateRequest::UpdateNotRequested),
        Err(RecordLayerError::ConnectionReset)
    );
}

// ===========================================================================
// 6. Mid-handshake freeze bound (fast client finishes; stalled resets cleanly)
// ===========================================================================

#[test]
fn t9_mid_handshake_freeze_bound_fast_completion_and_stalled_reset() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
    let cert = generate_ed25519_cert("freeze.sandbox.test");
    let job = JobId::new(6, 600);
    worker.register_key(job, CertId(1), cert.worker_key());

    let srv_cfg = Tls13ServerConfig::new(
        job,
        CertId(1),
        cert.scheme,
        vec![cert.cert_der.clone()],
        Arc::clone(&worker) as Arc<dyn RemoteSigner>,
    );

    // Case A: fast client finishes inside 50 ms bound -> preserved in transient snapshot!
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cert_der = cert.cert_der.clone();
        let pub_bytes = cert.public_key_bytes.clone();

        let cli_thread = thread::spawn(move || {
            let mut tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let cli_cert = TestCertBundle {
                cert_der,
                cert_pem: String::new(),
                public_key_bytes: pub_bytes,
                scheme: TlsSignatureScheme::Ed25519,
                pkcs8_der: Vec::new(),
            };
            let mut client = TestTls13Client::new(
                Tls13CipherSuite::Aes128GcmSha256,
                "freeze.sandbox.test",
                &cli_cert,
            );
            let ch = client.build_client_hello(true);
            tcp.write_all(&ch).unwrap();

            let mut buf = [0u8; 4096];
            let n = tcp.read(&mut buf).unwrap();
            let fin = client.process_server_flight(&buf[..n]);
            // Brief 10 ms jitter — well inside 50 ms freeze bound!
            thread::sleep(Duration::from_millis(10));
            tcp.write_all(&fin).unwrap();

            // Send encrypted app data to the post-migration warden!
            let wire = client.encrypt_app(b"survived-mid-handshake-freeze");
            tcp.write_all(&wire).unwrap();
            let n2 = tcp.read(&mut buf).unwrap();
            let (plain, _) = client.decrypt_server_bytes(&buf[..n2]);
            assert_eq!(plain, b"ack-survived-freeze");
        });

        let (mut srv_tcp, _) = listener.accept().unwrap();
        let mut hs = Tls13ServerHandshake::new(srv_cfg.clone());
        let mut tmp = [0u8; 2048];
        let n = srv_tcp.read(&mut tmp).unwrap();
        hs.feed_rx(&tmp[..n]);
        assert!(hs.poll().unwrap().is_none());
        let tx = hs.take_tx();
        srv_tcp.write_all(&tx).unwrap();

        let outcome = hs.freeze_with_bound(
            &mut srv_tcp,
            Duration::from_millis(50),
            SnapshotKind::Transient,
        );
        let (state, leftover) = match outcome {
            FreezeHandshakeOutcome::CompletedAndSnapshotted {
                state,
                leftover_ciphertext,
                elapsed,
                ..
            } => {
                assert!(
                    elapsed < Duration::from_millis(50),
                    "fast handshake should complete inside 50ms bound (elapsed={elapsed:?})"
                );
                (state, leftover_ciphertext)
            }
            other => panic!("expected CompletedAndSnapshotted, got {other:?}"),
        };

        let mut restored = Tls13RecordLayer::from_state_lazy(state).unwrap();
        if !leftover.is_empty() {
            restored.push_rx_ciphertext(&leftover);
        }
        let plain = tcp_read_decrypted_app_data(&mut restored, &mut srv_tcp)
            .unwrap()
            .unwrap();
        assert_eq!(plain, b"survived-mid-handshake-freeze");
        let ack = restored.encrypt_app_data(b"ack-survived-freeze").unwrap();
        srv_tcp.write_all(&ack).unwrap();

        cli_thread.join().unwrap();
    }

    // Case B: stalled client never sends Finished -> cleanly reset at ~50 ms bound!
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cert_der = cert.cert_der.clone();
        let pub_bytes = cert.public_key_bytes.clone();

        let cli_thread = thread::spawn(move || {
            let mut tcp = TcpStream::connect(addr).unwrap();
            let cli_cert = TestCertBundle {
                cert_der,
                cert_pem: String::new(),
                public_key_bytes: pub_bytes,
                scheme: TlsSignatureScheme::Ed25519,
                pkcs8_der: Vec::new(),
            };
            let mut client = TestTls13Client::new(
                Tls13CipherSuite::Aes128GcmSha256,
                "freeze.sandbox.test",
                &cli_cert,
            );
            let ch = client.build_client_hello(true);
            tcp.write_all(&ch).unwrap();
            // Intentionally stall past the 50 ms bound without sending Finished!
            thread::sleep(Duration::from_millis(140));
        });

        let (mut srv_tcp, _) = listener.accept().unwrap();
        let mut hs = Tls13ServerHandshake::new(srv_cfg);
        let mut tmp = [0u8; 2048];
        let n = srv_tcp.read(&mut tmp).unwrap();
        hs.feed_rx(&tmp[..n]);
        assert!(hs.poll().unwrap().is_none());
        let tx = hs.take_tx();
        srv_tcp.write_all(&tx).unwrap();

        let outcome = hs.freeze_with_bound(
            &mut srv_tcp,
            Duration::from_millis(50),
            SnapshotKind::Transient,
        );
        match outcome {
            FreezeHandshakeOutcome::TimedOutAndReset { state, elapsed } => {
                assert!(
                    elapsed >= Duration::from_millis(45) && elapsed < Duration::from_millis(250),
                    "freeze bound should trigger right around 50ms (elapsed={elapsed:?})"
                );
                assert_eq!(state.status, TlsConnStatus::Reset as u8);
                assert_eq!(state.client_app_traffic_secret, [0u8; 48]);
                assert_eq!(state.server_app_traffic_secret, [0u8; 48]);
                assert_eq!(state.rx_key, [0u8; 32]);
                assert_eq!(state.tx_key, [0u8; 32]);
            }
            other => panic!("expected TimedOutAndReset, got {other:?}"),
        }

        cli_thread.join().unwrap();
    }
}

// ===========================================================================
// 7. Worker signer isolation: domain separation, cross-job, pinned UDS, flood
// ===========================================================================

#[test]
fn t9_worker_signer_isolation_domain_separation_pinned_uds_and_rate_limiting() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit {
        burst: 5,
        per_second: 10.0,
        max_queue_depth: 64,
    });
    let cert_a = generate_ed25519_cert("a.sandbox.test");
    let cert_b = generate_ed25519_cert("b.sandbox.test");
    let job_a = JobId::new(7, 701);
    let job_b = JobId::new(7, 702);
    worker.register_key(job_a, CertId(1), cert_a.worker_key());
    worker.register_key(job_b, CertId(2), cert_b.worker_key());

    // 7a: Non-TLS-1.3 signing context MUST be rejected (cannot abuse worker as signing oracle)
    assert_eq!(
        worker.sign_certificate_verify(
            job_a,
            CertId(1),
            TlsSignatureScheme::Ed25519,
            b"arbitrary-compromised-warden-payload"
        ),
        Err(RemoteSignError::InvalidSigningContext)
    );
    assert_eq!(worker.rejected_context_count(), 1);

    // Client CertificateVerify prefix must also be rejected!
    let mut client_ctx = [0x20u8; 98];
    let cstr = b"TLS 1.3, client CertificateVerify\x00";
    client_ctx[64..64 + cstr.len()].copy_from_slice(cstr);
    let mut bad_client_ctx = client_ctx.to_vec();
    bad_client_ctx.extend_from_slice(&[0x33; 32]);
    assert_eq!(
        worker.sign_certificate_verify(
            job_a,
            CertId(1),
            TlsSignatureScheme::Ed25519,
            &bad_client_ctx
        ),
        Err(RemoteSignError::InvalidSigningContext)
    );
    assert_eq!(worker.rejected_context_count(), 2);

    // 7b: Cross-job CertId MUST be rejected!
    let mut valid_verify = TLS13_SERVER_VERIFY_PREFIX.to_vec();
    valid_verify.extend_from_slice(&[0xAB; 32]);
    assert_eq!(
        worker.sign_certificate_verify(
            job_a,
            CertId(2),
            TlsSignatureScheme::Ed25519,
            &valid_verify
        ),
        Err(RemoteSignError::UnknownCert)
    );

    // 7c: Pinned per-job UDS socket rejects spoofed JobId on wire!
    {
        let pinned_uds =
            UnixSocketRemoteSignerServer::start_in_temp_dir_for_job(Arc::clone(&worker), job_b)
                .unwrap();
        let pinned_cli = pinned_uds.connect_client().unwrap();
        // Attempting to claim job_a on job_b's pinned socket is rejected!
        assert_eq!(
            pinned_cli.sign_certificate_verify(
                job_a,
                CertId(1),
                TlsSignatureScheme::Ed25519,
                &valid_verify
            ),
            Err(RemoteSignError::UnknownCert)
        );
        // Legitimate request for job_b succeeds!
        let sig = pinned_cli
            .sign_certificate_verify(job_b, CertId(2), TlsSignatureScheme::Ed25519, &valid_verify)
            .unwrap();
        assert_eq!(sig.len(), 64);
    }

    // 7d: Flood isolation (Hazard B:F4.3) — sandbox A flood throttled without blocking sandbox B!
    worker.set_artificial_sign_delay(Duration::from_millis(1));

    let worker_flood = Arc::clone(&worker);
    let flood_payload = valid_verify.clone();
    let flood_handle = thread::spawn(move || {
        let mut ok = 0u32;
        let mut throttled = 0u32;
        for _ in 0..100 {
            match worker_flood.sign_certificate_verify(
                job_a,
                CertId(1),
                TlsSignatureScheme::Ed25519,
                &flood_payload,
            ) {
                Ok(_) => ok += 1,
                Err(RemoteSignError::RateLimited) => throttled += 1,
                Err(other) => panic!("unexpected flood error: {other:?}"),
            }
        }
        (ok, throttled)
    });

    // Independent control-plane loop (e.g. worker lease renewals) runs concurrently with flood
    // and MUST never block behind the dedicated signing thread/queue (Hazard B:F4.3).
    let worker_ctrl = Arc::clone(&worker);
    let ctrl_handle = thread::spawn(move || {
        let mut max_dt = Duration::ZERO;
        for _ in 0..50 {
            let t0 = Instant::now();
            let _ = worker_ctrl.signed_count();
            let _ = worker_ctrl.rate_limited_count();
            let dt = t0.elapsed();
            if dt > max_dt {
                max_dt = dt;
            }
            thread::sleep(Duration::from_millis(1));
        }
        max_dt
    });

    // Legitimate sandbox B completes 4 signing requests smoothly while sandbox A floods!
    let t0 = Instant::now();
    for _ in 0..4 {
        let sig = worker
            .sign_certificate_verify(job_b, CertId(2), TlsSignatureScheme::Ed25519, &valid_verify)
            .expect("sandbox B must NOT be starved by sandbox A flood");
        assert_eq!(sig.len(), 64);
    }
    let b_elapsed = t0.elapsed();

    let (a_ok, a_throttled) = flood_handle.join().unwrap();
    let max_ctrl_dt = ctrl_handle.join().unwrap();
    assert!(
        a_throttled >= 90,
        "sandbox A flood must be rate-limited (ok={a_ok}, throttled={a_throttled})"
    );
    assert!(
        b_elapsed < Duration::from_millis(150),
        "sandbox B must not stall behind sandbox A flood (elapsed={b_elapsed:?})"
    );
    assert!(
        max_ctrl_dt < Duration::from_millis(5),
        "worker control-plane reads must never stall behind signing queue (max={max_ctrl_dt:?})"
    );
    assert!(worker.rate_limited_count() >= 90);
}

// ===========================================================================
// 8. Per-port Terminate vs Passthrough with IPv4/IPv6 PROXY v2 + TLVs
// ===========================================================================

#[test]
fn t9_per_port_terminate_vs_passthrough_with_proxy_v2_ipv4_ipv6_and_tlvs() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
    let job = JobId::new(8, 800);

    let cert_ed = generate_ed25519_cert("term-ed.sandbox.test");
    let cert_p256 = generate_ecdsa_p256_cert("term-p256.sandbox.test");
    let guest_cert = generate_ed25519_cert("passthrough-guest.sandbox.test");

    worker.register_key(job, CertId(1), cert_ed.worker_key());
    worker.register_key(job, CertId(2), cert_p256.worker_key());

    let mut router = IngressTlsRouter::new(job, Arc::clone(&worker) as Arc<dyn RemoteSigner>);
    router.register_cert(CertId(1), cert_ed.tls_cert_chain());
    router.register_cert(CertId(2), cert_p256.tls_cert_chain());
    router.set_policy(
        443,
        PortTlsPolicy::Terminate {
            guest_port: 8080,
            cert_id: CertId(1),
        },
    );
    router.set_policy(
        444,
        PortTlsPolicy::Terminate {
            guest_port: 8081,
            cert_id: CertId(2),
        },
    );
    router.set_policy(8443, PortTlsPolicy::Passthrough { guest_port: 8443 });
    let router = Arc::new(router);

    // 8a: Terminate port 443 (CertId(1)) with IPv4 PROXY v2 + ALPN TLV
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen_addr = listener.local_addr().unwrap();
        let real_client_v4: SocketAddr = "203.0.113.77:51234".parse().unwrap();
        let edge_dst_v4: SocketAddr = "198.51.100.10:443".parse().unwrap();
        let expected_tlvs = vec![ProxyV2Tlv {
            kind: 0x01,
            value: b"h2".to_vec(),
        }];
        let raw_tlvs = encode_proxy_v2_tlvs(&expected_tlvs);

        let cert_der = cert_ed.cert_der.clone();
        let pub_bytes = cert_ed.public_key_bytes.clone();
        let edge_client = thread::spawn(move || {
            let mut tcp = TcpStream::connect(listen_addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let preamble = encode_proxy_v2(real_client_v4, edge_dst_v4, &raw_tlvs);
            tcp.write_all(&preamble).unwrap();

            let bundle = TestCertBundle {
                cert_der,
                cert_pem: String::new(),
                public_key_bytes: pub_bytes,
                scheme: TlsSignatureScheme::Ed25519,
                pkcs8_der: Vec::new(),
            };
            let mut client = TestTls13Client::new(
                Tls13CipherSuite::Aes128GcmSha256,
                "term-ed.sandbox.test",
                &bundle,
            );
            let ch = client.build_client_hello(true);
            tcp.write_all(&ch).unwrap();
            let mut tmp = [0u8; 4096];
            let n = tcp.read(&mut tmp).unwrap();
            let mut fin_and_app = client.process_server_flight(&tmp[..n]);
            fin_and_app.extend_from_slice(&client.encrypt_app(b"GET /v4 HTTP/1.1\r\n\r\n"));
            tcp.write_all(&fin_and_app).unwrap();

            let n2 = tcp.read(&mut tmp).unwrap();
            assert_eq!(
                client.decrypt_server_bytes(&tmp[..n2]).0,
                b"HTTP/1.1 200 OK\r\n\r\n"
            );
        });

        let (mut srv_tcp, peer) = listener.accept().unwrap();
        let accepted = router.accept_over_tcp(443, &mut srv_tcp, peer).unwrap();
        assert_eq!(accepted.client_peer_addr, real_client_v4);
        assert_eq!(accepted.dest_addr, Some(edge_dst_v4));
        assert_eq!(accepted.tlvs, expected_tlvs);
        assert_eq!(accepted.guest_port, 8080);

        match accepted.mode {
            IngressMode::Terminated {
                mut record_layer,
                server_name,
                cert_id,
                ..
            } => {
                assert_eq!(cert_id, CertId(1));
                assert_eq!(server_name.as_deref(), Some("term-ed.sandbox.test"));
                let req = tcp_read_decrypted_app_data(&mut record_layer, &mut srv_tcp)
                    .unwrap()
                    .unwrap();
                assert_eq!(req, b"GET /v4 HTTP/1.1\r\n\r\n");
                let resp = record_layer
                    .encrypt_app_data(b"HTTP/1.1 200 OK\r\n\r\n")
                    .unwrap();
                srv_tcp.write_all(&resp).unwrap();
            }
            IngressMode::Passthrough { .. } => panic!("expected Terminated mode"),
        }
        assert_eq!(worker.signed_count(), 1);
        edge_client.join().unwrap();
    }

    // 8b: Terminate port 444 (CertId(2), P-256) with IPv6 PROXY v2
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen_addr = listener.local_addr().unwrap();
        let real_client_v6: SocketAddr = "[2001:db8::abcd]:44321".parse().unwrap();
        let edge_dst_v6: SocketAddr = "[2001:db8::1]:444".parse().unwrap();

        let cert_der = cert_p256.cert_der.clone();
        let pub_bytes = cert_p256.public_key_bytes.clone();
        let edge_client = thread::spawn(move || {
            let mut tcp = TcpStream::connect(listen_addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            tcp.write_all(&encode_proxy_v2(real_client_v6, edge_dst_v6, &[]))
                .unwrap();

            let bundle = TestCertBundle {
                cert_der,
                cert_pem: String::new(),
                public_key_bytes: pub_bytes,
                scheme: TlsSignatureScheme::EcdsaSecp256r1Sha256,
                pkcs8_der: Vec::new(),
            };
            let mut client = TestTls13Client::new(
                Tls13CipherSuite::ChaCha20Poly1305Sha256,
                "term-p256.sandbox.test",
                &bundle,
            );
            let ch = client.build_client_hello(true);
            tcp.write_all(&ch).unwrap();
            let mut tmp = [0u8; 4096];
            let n = tcp.read(&mut tmp).unwrap();
            let mut fin_and_app = client.process_server_flight(&tmp[..n]);
            fin_and_app.extend_from_slice(&client.encrypt_app(b"v6-p256-ping"));
            tcp.write_all(&fin_and_app).unwrap();

            let n2 = tcp.read(&mut tmp).unwrap();
            assert_eq!(client.decrypt_server_bytes(&tmp[..n2]).0, b"v6-p256-pong");
        });

        let (mut srv_tcp, peer) = listener.accept().unwrap();
        let accepted = router.accept_over_tcp(444, &mut srv_tcp, peer).unwrap();
        assert_eq!(accepted.client_peer_addr, real_client_v6);
        assert_eq!(accepted.guest_port, 8081);
        match accepted.mode {
            IngressMode::Terminated {
                mut record_layer,
                cert_id,
                ..
            } => {
                assert_eq!(cert_id, CertId(2));
                let req = tcp_read_decrypted_app_data(&mut record_layer, &mut srv_tcp)
                    .unwrap()
                    .unwrap();
                assert_eq!(req, b"v6-p256-ping");
                let resp = record_layer.encrypt_app_data(b"v6-p256-pong").unwrap();
                srv_tcp.write_all(&resp).unwrap();
            }
            IngressMode::Passthrough { .. } => panic!("expected Terminated mode"),
        }
        assert_eq!(worker.signed_count(), 2);
        edge_client.join().unwrap();
    }

    // 8c: Passthrough port 8443 with IPv6 PROXY v2 — strips ONLY preamble, forwards raw TLS to guest!
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen_addr = listener.local_addr().unwrap();
        let real_client_v6: SocketAddr = "[2001:db8::cafe]:60000".parse().unwrap();
        let edge_dst_v6: SocketAddr = "[2001:db8::1]:8443".parse().unwrap();

        let cert_der = guest_cert.cert_der.clone();
        let pub_bytes = guest_cert.public_key_bytes.clone();
        let edge_client = thread::spawn(move || {
            let mut tcp = TcpStream::connect(listen_addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            tcp.write_all(&encode_proxy_v2(real_client_v6, edge_dst_v6, &[]))
                .unwrap();

            let bundle = TestCertBundle {
                cert_der,
                cert_pem: String::new(),
                public_key_bytes: pub_bytes,
                scheme: TlsSignatureScheme::Ed25519,
                pkcs8_der: Vec::new(),
            };
            let mut client = TestTls13Client::new(
                Tls13CipherSuite::Aes128GcmSha256,
                "passthrough-guest.sandbox.test",
                &bundle,
            );
            let ch = client.build_client_hello(true);
            tcp.write_all(&ch).unwrap();
            let mut tmp = [0u8; 4096];
            let n = tcp.read(&mut tmp).unwrap();
            let mut fin_and_app = client.process_server_flight(&tmp[..n]);
            fin_and_app.extend_from_slice(&client.encrypt_app(b"e2e-guest-ciphertext"));
            tcp.write_all(&fin_and_app).unwrap();

            let n2 = tcp.read(&mut tmp).unwrap();
            assert_eq!(
                client.decrypt_server_bytes(&tmp[..n2]).0,
                b"guest-terminated-ok"
            );
        });

        let (mut srv_tcp, peer) = listener.accept().unwrap();
        let accepted = router.accept_over_tcp(8443, &mut srv_tcp, peer).unwrap();
        assert_eq!(accepted.client_peer_addr, real_client_v6);
        assert_eq!(accepted.guest_port, 8443);

        // Guest terminates TLS itself directly over the stripped stream!
        match accepted.mode {
            IngressMode::Passthrough { initial_ciphertext } => {
                let guest_worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
                let guest_job = JobId::new(99, 99);
                guest_worker.register_key(guest_job, CertId(99), guest_cert.worker_key());
                let guest_cfg = Tls13ServerConfig::new(
                    guest_job,
                    CertId(99),
                    guest_cert.scheme,
                    vec![guest_cert.cert_der.clone()],
                    guest_worker as Arc<dyn RemoteSigner>,
                );
                let mut guest_hs = Tls13ServerHandshake::new(guest_cfg);
                if !initial_ciphertext.is_empty() {
                    guest_hs.feed_rx(&initial_ciphertext);
                }
                let mut tmp = [0u8; 4096];
                let mut guest_layer = loop {
                    if let Some(est) = guest_hs.poll().unwrap() {
                        let tx = guest_hs.take_tx();
                        if !tx.is_empty() {
                            srv_tcp.write_all(&tx).unwrap();
                        }
                        break est.record_layer;
                    }
                    let tx = guest_hs.take_tx();
                    if !tx.is_empty() {
                        srv_tcp.write_all(&tx).unwrap();
                    }
                    let n = srv_tcp.read(&mut tmp).unwrap();
                    guest_hs.feed_rx(&tmp[..n]);
                };
                let plain = tcp_read_decrypted_app_data(&mut guest_layer, &mut srv_tcp)
                    .unwrap()
                    .unwrap();
                assert_eq!(plain, b"e2e-guest-ciphertext");
                let reply = guest_layer
                    .encrypt_app_data(b"guest-terminated-ok")
                    .unwrap();
                srv_tcp.write_all(&reply).unwrap();
            }
            IngressMode::Terminated { .. } => panic!("expected Passthrough mode"),
        }
        // Warden's worker signer MUST NOT have been invoked for Passthrough!
        assert_eq!(worker.signed_count(), 2);
        edge_client.join().unwrap();
    }
}

// ===========================================================================
// 9. Real external `openssl s_client` interop: handshake, HRR, live migration,
//    blue-green standby commit, and post-migration bidirectional KeyUpdate!
// ===========================================================================

#[test]
fn t9_openssl_s_client_real_interop_migration_hrr_and_key_update() {
    let Ok(vout) = Command::new("openssl").arg("version").output() else {
        eprintln!("SKIPPING openssl interop: `openssl` binary not found on PATH");
        return;
    };
    assert!(vout.status.success(), "openssl version failed");

    let tmp_dir = TempDirGuard::new("rvisor-t9-openssl-interop");
    let p256_cert = generate_ecdsa_p256_cert("localhost");
    let ed_cert = generate_ed25519_cert("localhost");
    let p256_ca_path = tmp_dir.path.join("ca-p256.pem");
    let ed_ca_path = tmp_dir.path.join("ca-ed25519.pem");
    std::fs::write(&p256_ca_path, &p256_cert.cert_pem).expect("write P-256 CA PEM");
    std::fs::write(&ed_ca_path, &ed_cert.cert_pem).expect("write Ed25519 CA PEM");

    let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
    let uds = UnixSocketRemoteSignerServer::start_in_temp_dir(Arc::clone(&worker))
        .expect("start UDS signer");
    let job = JobId::new(9, 900);
    worker.register_key(job, CertId(1), p256_cert.worker_key());
    worker.register_key(job, CertId(2), ed_cert.worker_key());

    struct OpenSslScenario<'a> {
        label: &'static str,
        cert_id: CertId,
        cert: &'a TestCertBundle,
        ca_path: &'a PathBuf,
        suite: Tls13CipherSuite,
        use_uds: bool,
        force_hrr: bool,
        use_compact: bool,
    }

    // Run 3 real OpenSSL s_client scenarios covering:
    // - ECDSA P-256 over UDS IPC + AES_128_GCM_SHA256 + full 216B row + standby guard + KeyUpdate
    // - Ed25519 + HelloRetryRequest (-groups P-256:X25519) + CHACHA20_POLY1305 + compact 120B row + KeyUpdate
    // - ECDSA P-256 + AES_256_GCM_SHA384 (SHA-384 48B secrets) + live migration + KeyUpdate
    let scenarios = [
        OpenSslScenario {
            label: "p256-uds-aes128",
            cert_id: CertId(1),
            cert: &p256_cert,
            ca_path: &p256_ca_path,
            suite: Tls13CipherSuite::Aes128GcmSha256,
            use_uds: true,
            force_hrr: false,
            use_compact: false,
        },
        OpenSslScenario {
            label: "ed25519-hrr-chacha20",
            cert_id: CertId(2),
            cert: &ed_cert,
            ca_path: &ed_ca_path,
            suite: Tls13CipherSuite::ChaCha20Poly1305Sha256,
            use_uds: false,
            force_hrr: true,
            use_compact: true,
        },
        OpenSslScenario {
            label: "p256-aes256-sha384",
            cert_id: CertId(1),
            cert: &p256_cert,
            ca_path: &p256_ca_path,
            suite: Tls13CipherSuite::Aes256GcmSha384,
            use_uds: true,
            force_hrr: false,
            use_compact: true,
        },
    ];

    for scenario in &scenarios {
        let OpenSslScenario {
            label,
            cert_id,
            cert,
            ca_path,
            suite,
            use_uds,
            force_hrr,
            use_compact,
        } = *scenario;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let signer: Arc<dyn RemoteSigner> = if use_uds {
            Arc::new(uds.connect_client().expect("connect UDS client"))
        } else {
            Arc::clone(&worker) as Arc<dyn RemoteSigner>
        };
        let srv_cfg = Tls13ServerConfig::new(
            job,
            cert_id,
            cert.scheme,
            vec![cert.cert_der.clone()],
            signer,
        )
        .with_cipher_suites(vec![suite]);

        let srv_thread = thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut hs = Tls13ServerHandshake::new(srv_cfg);
            let mut tmp = [0u8; 4096];

            let est = loop {
                if let Some(est) = hs.poll().expect("handshake poll against openssl s_client") {
                    let tx = hs.take_tx();
                    if !tx.is_empty() {
                        tcp.write_all(&tx).unwrap();
                        tcp.flush().unwrap();
                    }
                    break est;
                }
                let tx = hs.take_tx();
                if !tx.is_empty() {
                    tcp.write_all(&tx).unwrap();
                    tcp.flush().unwrap();
                }
                let n = tcp.read(&mut tmp).unwrap();
                assert!(
                    n > 0,
                    "[{label}] unexpected EOF from openssl during handshake"
                );
                hs.feed_rx(&tmp[..n]);
            };
            assert_eq!(est.suite, suite);
            assert_eq!(est.server_name.as_deref(), Some("localhost"));
            let mut old_warden = est.record_layer;

            // Pre-migration bidirectional exchange
            let m1 = tcp_read_decrypted_app_data(&mut old_warden, &mut tcp)
                .unwrap()
                .unwrap();
            assert_eq!(m1, format!("hello-{label}-pre\n").as_bytes());
            let r1 = old_warden
                .encrypt_app_data(format!("ack-{label}-pre\n").as_bytes())
                .unwrap();
            tcp.write_all(&r1).unwrap();
            tcp.flush().unwrap();

            // LIVE TRANSIENT MIGRATION with blue-green standby guard!
            let leftover = old_warden.take_buffered_rx_ciphertext();
            let restored_state = if use_compact {
                let row = old_warden
                    .snapshot(SnapshotKind::Transient)
                    .encode_compact(SnapshotKind::Transient);
                SerializableTls13State::decode_compact_deferred(&row).unwrap()
            } else {
                let row = old_warden
                    .snapshot(SnapshotKind::Transient)
                    .encode_full(SnapshotKind::Transient);
                SerializableTls13State::decode_full(&row).unwrap()
            };

            let mut new_warden = Tls13RecordLayer::from_state_standby(restored_state).unwrap();
            if !leftover.is_empty() {
                new_warden.push_rx_ciphertext(&leftover);
            }
            // Standby guard MUST reject TX before old warden is retired and standby is committed!
            assert_eq!(
                new_warden.encrypt_app_data(b"blocked-in-standby"),
                Err(RecordLayerError::StandbyNotCommitted)
            );
            // Retire old warden, then commit standby!
            drop(old_warden);
            new_warden.commit_standby();

            // Post-migration server-initiated KeyUpdate(UpdateRequested) against real OpenSSL 3.x!
            let ku = new_warden
                .initiate_key_update(KeyUpdateRequest::UpdateRequested)
                .unwrap();
            tcp.write_all(&ku).unwrap();
            tcp.flush().unwrap();

            // Immediately send gen-1 app data under the newly ratcheted server TX key!
            let r2 = new_warden
                .encrypt_app_data(format!("ack-{label}-post-gen1\n").as_bytes())
                .unwrap();
            tcp.write_all(&r2).unwrap();
            tcp.flush().unwrap();

            // OpenSSL processes KeyUpdate(UpdateRequested), responds with its own
            // KeyUpdate(UpdateNotRequested), and encrypts its next line under gen-1!
            let m2 = tcp_read_decrypted_app_data(&mut new_warden, &mut tcp)
                .unwrap()
                .unwrap();
            assert_eq!(m2, format!("hello-{label}-post-gen1\n").as_bytes());
            assert!(
                new_warden.key_update_generation() >= 2,
                "[{label}] expected both TX and RX key ratchets with OpenSSL"
            );

            let close = new_warden.encrypt_close_notify().unwrap();
            let _ = tcp.write_all(&close);
        });

        let mut args = vec![
            "s_client".to_owned(),
            "-connect".to_owned(),
            addr.to_string(),
            "-tls1_3".to_owned(),
            "-ciphersuites".to_owned(),
            suite.name().to_owned(),
            "-servername".to_owned(),
            "localhost".to_owned(),
            "-verify_hostname".to_owned(),
            "localhost".to_owned(),
            "-CAfile".to_owned(),
            ca_path.to_str().unwrap().to_owned(),
            "-verify_return_error".to_owned(),
            "-quiet".to_owned(),
            "-ign_eof".to_owned(),
        ];
        if force_hrr {
            args.push("-groups".to_owned());
            args.push("P-256:X25519".to_owned());
        }

        let mut child = ChildGuard::new(
            Command::new("openssl")
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn openssl s_client"),
        );

        let mut stdin = child.child.stdin.take().unwrap();
        let stdout = child.child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);

        stdin
            .write_all(format!("hello-{label}-pre\n").as_bytes())
            .unwrap();
        stdin.flush().unwrap();

        let mut line1 = String::new();
        reader.read_line(&mut line1).unwrap();
        assert_eq!(line1, format!("ack-{label}-pre\n"));

        let mut line2 = String::new();
        reader.read_line(&mut line2).unwrap();
        assert_eq!(line2, format!("ack-{label}-post-gen1\n"));

        stdin
            .write_all(format!("hello-{label}-post-gen1\n").as_bytes())
            .unwrap();
        stdin.flush().unwrap();
        drop(stdin);

        srv_thread.join().unwrap();
    }
}

// ===========================================================================
// 10. Negative / adversarial checks: bad MAC, corrupt snapshots, unknown port
// ===========================================================================

#[test]
fn t9_negative_tamper_corrupt_snapshot_and_router_errors() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
    let cert = generate_ed25519_cert("neg.sandbox.test");
    let job = JobId::new(10, 1000);
    worker.register_key(job, CertId(1), cert.worker_key());

    let cfg = Tls13ServerConfig::new(
        job,
        CertId(1),
        cert.scheme,
        vec![cert.cert_der.clone()],
        Arc::clone(&worker) as Arc<dyn RemoteSigner>,
    );
    let (mut client, mut server, _) = handshake_in_memory(
        cfg,
        Tls13CipherSuite::Aes128GcmSha256,
        "neg.sandbox.test",
        &cert,
        false,
    );

    // 10a: Bit flip in ciphertext MUST trigger BadRecordMac
    let mut wire = client.encrypt_app(b"authentic-message");
    let last = wire.len() - 1;
    wire[last] ^= 0x01;
    server.push_rx_ciphertext(&wire);
    assert_eq!(
        server.try_decrypt_next(),
        Err(RecordLayerError::BadRecordMac)
    );

    // 10b: Corrupt serialized rows rejected
    let mut bad_compact = server
        .snapshot(SnapshotKind::Transient)
        .encode_compact(SnapshotKind::Transient);
    bad_compact[0] = 99; // invalid schema version
    assert_eq!(
        SerializableTls13State::decode_compact(&bad_compact).unwrap_err(),
        RecordLayerError::CorruptSnapshot
    );

    let mut bad_full = server
        .snapshot(SnapshotKind::Transient)
        .encode_full(SnapshotKind::Transient);
    bad_full[1] = 0x7f; // invalid status
    assert_eq!(
        SerializableTls13State::decode_full(&bad_full).unwrap_err(),
        RecordLayerError::CorruptSnapshot
    );

    // 10c: Router rejects unregistered CertId
    let router = IngressTlsRouter::new(job, Arc::clone(&worker) as Arc<dyn RemoteSigner>);
    assert!(matches!(
        router.server_config_for_cert(CertId(999)),
        Err(rvisor_kernel_net::tls::IngressError::UnknownCert(CertId(
            999
        )))
    ));
}
