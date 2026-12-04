//! TLS 1.3 handshake wire message parsing and serialization helpers.

use crate::tls::crypto::{AeadCipher, Tls13CipherSuite};
use crate::tls::record::{
    CONTENT_TYPE_APPLICATION_DATA, CONTENT_TYPE_HANDSHAKE, compute_tls13_nonce,
};
use crate::tls::signer::TlsSignatureScheme;

use super::Tls13HandshakeError;

const EXT_SERVER_NAME: u16 = 0x0000;
const EXT_SUPPORTED_GROUPS: u16 = 0x000a;
const EXT_SIGNATURE_ALGORITHMS: u16 = 0x000d;
const EXT_SUPPORTED_VERSIONS: u16 = 0x002b;
const EXT_KEY_SHARE: u16 = 0x0033;

pub(super) const GROUP_X25519: u16 = 0x001d;
const TLS_VERSION_1_3: u16 = 0x0304;

const HS_CLIENT_HELLO: u8 = 1;
const HS_SERVER_HELLO: u8 = 2;
pub(super) const HS_ENCRYPTED_EXTENSIONS: u8 = 8;
const HS_CERTIFICATE: u8 = 11;
const HS_CERTIFICATE_VERIFY: u8 = 15;
pub(super) const HS_FINISHED: u8 = 20;
pub(super) const HS_MESSAGE_HASH: u8 = 254;

/// RFC 8446 §4.1.3 `HelloRetryRequest` magic `ServerHello.random`.
const HELLO_RETRY_REQUEST_RANDOM: [u8; 32] = [
    0xCF, 0x21, 0xAD, 0x74, 0xE5, 0x9A, 0x61, 0x11, 0xBE, 0x1D, 0x8C, 0x02, 0x1E, 0x65, 0xB8, 0x91,
    0xC2, 0xA2, 0x11, 0x16, 0x7A, 0xBB, 0x8C, 0x5E, 0x07, 0x9E, 0x09, 0xE2, 0xC8, 0xA8, 0x33, 0x9C,
];

pub(super) struct ParsedClientHello {
    pub(super) legacy_session_id: Vec<u8>,
    pub(super) cipher_suites: Vec<u16>,
    pub(super) supports_tls13: bool,
    pub(super) supported_groups: Vec<u16>,
    pub(super) signature_algorithms: Vec<u16>,
    pub(super) x25519_key_share: Option<[u8; 32]>,
    pub(super) server_name: Option<String>,
}

pub(super) fn parse_client_hello(msg: &[u8]) -> Result<ParsedClientHello, Tls13HandshakeError> {
    if msg.len() < 4 || msg[0] != HS_CLIENT_HELLO {
        return Err(Tls13HandshakeError::UnexpectedMessage(
            "expected ClientHello",
        ));
    }
    let body_len = u32::from_be_bytes([0, msg[1], msg[2], msg[3]]) as usize;
    if msg.len() != 4 + body_len {
        return Err(Tls13HandshakeError::DecodeError(
            "ClientHello length mismatch",
        ));
    }
    let mut cur = &msg[4..];

    // legacy_version (2) + random (32)
    if cur.len() < 34 {
        return Err(Tls13HandshakeError::DecodeError("ClientHello truncated"));
    }
    cur = &cur[34..];

    // legacy_session_id
    if cur.is_empty() {
        return Err(Tls13HandshakeError::DecodeError("missing session id len"));
    }
    let sid_len = cur[0] as usize;
    cur = &cur[1..];
    if sid_len > 32 || cur.len() < sid_len {
        return Err(Tls13HandshakeError::DecodeError("invalid session id"));
    }
    let legacy_session_id = cur[..sid_len].to_vec();
    cur = &cur[sid_len..];

    // cipher_suites
    if cur.len() < 2 {
        return Err(Tls13HandshakeError::DecodeError("missing cipher_suites"));
    }
    let cs_len = u16::from_be_bytes([cur[0], cur[1]]) as usize;
    cur = &cur[2..];
    if cs_len == 0 || !cs_len.is_multiple_of(2) || cur.len() < cs_len {
        return Err(Tls13HandshakeError::DecodeError("invalid cipher_suites"));
    }
    let mut cipher_suites = Vec::with_capacity(cs_len / 2);
    for &pair in cur[..cs_len].as_chunks::<2>().0 {
        cipher_suites.push(u16::from_be_bytes(pair));
    }
    cur = &cur[cs_len..];

    // legacy_compression_methods
    if cur.is_empty() {
        return Err(Tls13HandshakeError::DecodeError(
            "missing compression methods",
        ));
    }
    let comp_len = cur[0] as usize;
    cur = &cur[1..];
    if comp_len == 0 || cur.len() < comp_len || !cur[..comp_len].contains(&0u8) {
        return Err(Tls13HandshakeError::DecodeError(
            "invalid compression methods",
        ));
    }
    cur = &cur[comp_len..];

    // extensions
    if cur.len() < 2 {
        return Err(Tls13HandshakeError::ProtocolVersionUnsupported);
    }
    let exts_len = u16::from_be_bytes([cur[0], cur[1]]) as usize;
    cur = &cur[2..];
    if cur.len() != exts_len {
        return Err(Tls13HandshakeError::DecodeError(
            "extensions length mismatch",
        ));
    }

    let mut supports_tls13 = false;
    let mut supported_groups = Vec::new();
    let mut signature_algorithms = Vec::new();
    let mut x25519_key_share = None;
    let mut server_name = None;

    while !cur.is_empty() {
        if cur.len() < 4 {
            return Err(Tls13HandshakeError::DecodeError(
                "truncated extension header",
            ));
        }
        let ext_type = u16::from_be_bytes([cur[0], cur[1]]);
        let ext_len = u16::from_be_bytes([cur[2], cur[3]]) as usize;
        cur = &cur[4..];
        if cur.len() < ext_len {
            return Err(Tls13HandshakeError::DecodeError("truncated extension body"));
        }
        let body = &cur[..ext_len];
        cur = &cur[ext_len..];

        match ext_type {
            EXT_SUPPORTED_VERSIONS => {
                if body.is_empty() {
                    return Err(Tls13HandshakeError::DecodeError("empty supported_versions"));
                }
                let vlen = body[0] as usize;
                if !vlen.is_multiple_of(2) || body.len() != 1 + vlen {
                    return Err(Tls13HandshakeError::DecodeError(
                        "invalid supported_versions",
                    ));
                }
                for &pair in body[1..].as_chunks::<2>().0 {
                    if u16::from_be_bytes(pair) == TLS_VERSION_1_3 {
                        supports_tls13 = true;
                    }
                }
            }
            EXT_SUPPORTED_GROUPS => {
                if body.len() < 2 {
                    return Err(Tls13HandshakeError::DecodeError("invalid supported_groups"));
                }
                let glen = u16::from_be_bytes([body[0], body[1]]) as usize;
                if !glen.is_multiple_of(2) || body.len() != 2 + glen {
                    return Err(Tls13HandshakeError::DecodeError("invalid supported_groups"));
                }
                for &pair in body[2..].as_chunks::<2>().0 {
                    supported_groups.push(u16::from_be_bytes(pair));
                }
            }
            EXT_SIGNATURE_ALGORITHMS => {
                if body.len() < 2 {
                    return Err(Tls13HandshakeError::DecodeError(
                        "invalid signature_algorithms",
                    ));
                }
                let slen = u16::from_be_bytes([body[0], body[1]]) as usize;
                if !slen.is_multiple_of(2) || body.len() != 2 + slen {
                    return Err(Tls13HandshakeError::DecodeError(
                        "invalid signature_algorithms",
                    ));
                }
                for &pair in body[2..].as_chunks::<2>().0 {
                    signature_algorithms.push(u16::from_be_bytes(pair));
                }
            }
            EXT_KEY_SHARE => {
                if body.len() < 2 {
                    return Err(Tls13HandshakeError::DecodeError("invalid key_share"));
                }
                let klen = u16::from_be_bytes([body[0], body[1]]) as usize;
                if body.len() != 2 + klen {
                    return Err(Tls13HandshakeError::DecodeError("invalid key_share length"));
                }
                let mut ks = &body[2..];
                while !ks.is_empty() {
                    if ks.len() < 4 {
                        return Err(Tls13HandshakeError::DecodeError(
                            "truncated key_share entry",
                        ));
                    }
                    let group = u16::from_be_bytes([ks[0], ks[1]]);
                    let elen = u16::from_be_bytes([ks[2], ks[3]]) as usize;
                    ks = &ks[4..];
                    if ks.len() < elen {
                        return Err(Tls13HandshakeError::DecodeError(
                            "truncated key_share bytes",
                        ));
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

pub(super) fn build_server_hello(
    server_random: &[u8; 32],
    legacy_session_id: &[u8],
    suite: Tls13CipherSuite,
    server_x25519_pub: &[u8; 32],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(128);
    body.extend_from_slice(&[0x03, 0x03]);
    body.extend_from_slice(server_random);
    body.push(legacy_session_id.len() as u8);
    body.extend_from_slice(legacy_session_id);
    body.extend_from_slice(&suite.wire_id().to_be_bytes());
    body.push(0x00);

    let mut exts = Vec::with_capacity(46);
    exts.extend_from_slice(&EXT_SUPPORTED_VERSIONS.to_be_bytes());
    exts.extend_from_slice(&2u16.to_be_bytes());
    exts.extend_from_slice(&TLS_VERSION_1_3.to_be_bytes());
    exts.extend_from_slice(&EXT_KEY_SHARE.to_be_bytes());
    exts.extend_from_slice(&36u16.to_be_bytes());
    exts.extend_from_slice(&GROUP_X25519.to_be_bytes());
    exts.extend_from_slice(&32u16.to_be_bytes());
    exts.extend_from_slice(server_x25519_pub);

    body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    body.extend_from_slice(&exts);

    wrap_handshake_msg(HS_SERVER_HELLO, &body)
}

pub(super) fn build_hello_retry_request(
    legacy_session_id: &[u8],
    suite: Tls13CipherSuite,
) -> Vec<u8> {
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

pub(super) fn build_certificate_msg(cert_chain_der: &[Vec<u8>]) -> Vec<u8> {
    let mut list = Vec::new();
    for cert in cert_chain_der {
        let len = cert.len();
        list.push(((len >> 16) & 0xff) as u8);
        list.push(((len >> 8) & 0xff) as u8);
        list.push((len & 0xff) as u8);
        list.extend_from_slice(cert);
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

pub(super) fn build_certificate_verify_msg(scheme: TlsSignatureScheme, sig: &[u8]) -> Vec<u8> {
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

pub(super) fn write_plaintext_record(out: &mut Vec<u8>, content_type: u8, payload: &[u8]) {
    out.reserve(5 + payload.len());
    out.push(content_type);
    out.extend_from_slice(&[0x03, 0x03]);
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
}

pub(super) fn write_encrypted_hs_record(
    out: &mut Vec<u8>,
    cipher: &AeadCipher,
    iv: &[u8; 12],
    seq: u64,
    plaintext: &[u8],
) -> Result<(), Tls13HandshakeError> {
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
        .map_err(Tls13HandshakeError::Crypto)?;
    out.extend_from_slice(&tag);
    Ok(())
}
