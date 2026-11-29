//! Shared bench TLS material: a pure-Rust (`ring` only) ECDSA P-256 CA + leaf X.509 v3 chain.
#![allow(dead_code)]

use std::fmt::Write as _;
use std::sync::Arc;

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::client::ClientConfig;
use rustls::{RootCertStore, ServerConfig};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};

pub const BENCH_SNI_HOST: &str = "svc.apps.rvisor.test";

fn der_len(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![len as u8]
    } else if len <= 0xff {
        vec![0x81, len as u8]
    } else {
        vec![0x82, (len >> 8) as u8, (len & 0xff) as u8]
    }
}

fn der_tlv(tag: u8, val: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + val.len());
    out.push(tag);
    out.extend_from_slice(&der_len(val.len()));
    out.extend_from_slice(val);
    out
}

fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
    let mut inner = Vec::new();
    for item in items {
        inner.extend_from_slice(item);
    }
    der_tlv(0x30, &inner)
}

fn der_set(items: &[Vec<u8>]) -> Vec<u8> {
    let mut inner = Vec::new();
    for item in items {
        inner.extend_from_slice(item);
    }
    der_tlv(0x31, &inner)
}

fn der_oid(oid: &[u8]) -> Vec<u8> {
    der_tlv(0x06, oid)
}

fn der_bit_string(unused: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(1 + data.len());
    v.push(unused);
    v.extend_from_slice(data);
    der_tlv(0x03, &v)
}

fn der_ext(oid: &[u8], critical: bool, val: &[u8]) -> Vec<u8> {
    let mut parts = vec![der_oid(oid)];
    if critical {
        parts.push(der_tlv(0x01, &[0xff]));
    }
    parts.push(der_tlv(0x04, val));
    der_seq(&parts)
}

fn encode_pem(label: &str, der: &[u8]) -> String {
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
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    let _ = writeln!(out, "-----END {label}-----");
    out
}

#[derive(Clone)]
pub struct BenchTlsMaterial {
    pub ca_cert_der: Vec<u8>,
    pub leaf_cert_der: Vec<u8>,
    pub key_pkcs8_der: Vec<u8>,
    pub combined_pem: String,
    pub server_name: ServerName<'static>,
}

impl BenchTlsMaterial {
    pub fn generate() -> Self {
        let rng = SystemRandom::new();
        let sig_alg = der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])]);
        let spki_alg = der_seq(&[
            der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
            der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
        ]);
        let cn = |name: &str| {
            der_seq(&[der_set(&[der_seq(&[
                der_oid(&[0x55, 0x04, 0x03]),
                der_tlv(0x0c, name.as_bytes()),
            ])])])
        };
        let validity = der_seq(&[
            der_tlv(0x17, b"200101000000Z"),
            der_tlv(0x17, b"491231235959Z"),
        ]);

        // 1. CA certificate.
        let ca_doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .expect("generate CA P-256");
        let ca_kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_doc.as_ref(), &rng)
                .expect("parse CA P-256");
        let ca_spki = der_seq(&[
            spki_alg.clone(),
            der_bit_string(0, ca_kp.public_key().as_ref()),
        ]);
        let mut ca_serial = [0u8; 8];
        rng.fill(&mut ca_serial).unwrap();
        ca_serial[0] = (ca_serial[0] & 0x7f) | 0x01;
        let ca_name = cn("rvisor-bench-ca");
        let ca_bc = der_ext(
            &[0x55, 0x1d, 0x13],
            true,
            &der_seq(&[der_tlv(0x01, &[0xff])]),
        );
        let ca_ku = der_ext(&[0x55, 0x1d, 0x0f], true, &der_bit_string(1, &[0x06]));
        let ca_exts = der_tlv(0xa3, &der_seq(&[ca_bc, ca_ku]));
        let version = der_tlv(0xa0, &der_tlv(0x02, &[2]));
        let ca_tbs = der_seq(&[
            version.clone(),
            der_tlv(0x02, &ca_serial),
            sig_alg.clone(),
            ca_name.clone(),
            validity.clone(),
            ca_name.clone(),
            ca_spki,
            ca_exts,
        ]);
        let ca_sig = ca_kp.sign(&rng, &ca_tbs).unwrap();
        let ca_cert_der = der_seq(&[ca_tbs, sig_alg.clone(), der_bit_string(0, ca_sig.as_ref())]);

        // 2. End-entity server certificate signed by CA.
        let leaf_doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .expect("generate leaf P-256");
        let leaf_kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_doc.as_ref(), &rng)
                .expect("parse leaf P-256");
        let leaf_spki = der_seq(&[spki_alg, der_bit_string(0, leaf_kp.public_key().as_ref())]);
        let mut leaf_serial = [0u8; 8];
        rng.fill(&mut leaf_serial).unwrap();
        leaf_serial[0] = (leaf_serial[0] & 0x7f) | 0x01;
        let leaf_name = cn(BENCH_SNI_HOST);
        let leaf_bc = der_ext(&[0x55, 0x1d, 0x13], true, &der_seq(&[]));
        let leaf_ku = der_ext(&[0x55, 0x1d, 0x0f], true, &der_bit_string(7, &[0x80]));
        let leaf_eku = der_ext(
            &[0x55, 0x1d, 0x25],
            false,
            &der_seq(&[der_oid(&[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]),
        );
        let leaf_san = der_ext(
            &[0x55, 0x1d, 0x11],
            false,
            &der_seq(&[
                der_tlv(0x82, BENCH_SNI_HOST.as_bytes()),
                der_tlv(0x82, b"*.apps.rvisor.test"),
                der_tlv(0x82, b"localhost"),
            ]),
        );
        let leaf_exts = der_tlv(0xa3, &der_seq(&[leaf_bc, leaf_ku, leaf_eku, leaf_san]));
        let leaf_tbs = der_seq(&[
            version,
            der_tlv(0x02, &leaf_serial),
            sig_alg.clone(),
            ca_name,
            validity,
            leaf_name,
            leaf_spki,
            leaf_exts,
        ]);
        let leaf_sig = ca_kp.sign(&rng, &leaf_tbs).unwrap();
        let leaf_cert_der = der_seq(&[leaf_tbs, sig_alg, der_bit_string(0, leaf_sig.as_ref())]);

        let key_pkcs8_der = leaf_doc.as_ref().to_vec();
        let combined_pem = format!(
            "{}{}{}",
            encode_pem("CERTIFICATE", &leaf_cert_der),
            encode_pem("CERTIFICATE", &ca_cert_der),
            encode_pem("PRIVATE KEY", &key_pkcs8_der),
        );
        let server_name = ServerName::try_from(BENCH_SNI_HOST.to_owned()).unwrap();

        Self {
            ca_cert_der,
            leaf_cert_der,
            key_pkcs8_der,
            combined_pem,
            server_name,
        }
    }

    pub fn client_config_h2(&self) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(self.ca_cert_der.clone()))
            .expect("add bench CA");
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        cfg.resumption = rustls::client::Resumption::disabled();
        Arc::new(cfg)
    }

    pub fn server_config_h2(&self) -> Arc<ServerConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8_der.clone()));
        let mut cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(self.leaf_cert_der.clone())], key)
            .expect("server cert");
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        cfg.send_tls13_tickets = 0;
        Arc::new(cfg)
    }
}
