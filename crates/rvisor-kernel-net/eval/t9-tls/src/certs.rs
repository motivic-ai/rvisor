#![forbid(unsafe_code)]

//! Self-signed Ed25519 and ECDSA P-256 test certificate generation.
//!
//! Private key material is handed directly to `WorkerRemoteSigner` and never enters
//! the warden's certificate chain or serialized state.

use ed25519_dalek::SigningKey as Ed25519SigningKey;
use p256::ecdsa::SigningKey as P256SigningKey;
use p256::pkcs8::EncodePrivateKey;
use rcgen::{CertificateParams, DnType, KeyPair, SanType};
use rustls_pki_types::CertificateDer;

/// Test key + certificate bundle where the private key is kept strictly for `WorkerRemoteSigner`.
pub struct GeneratedCertBundle {
    /// End-entity certificate in DER format (safe to share with the warden).
    pub cert_der: CertificateDer<'static>,
    /// PEM-encoded certificate (for `openssl s_client -CAfile`).
    pub cert_pem: String,
    /// Private key material (kept strictly inside `WorkerRemoteSigner`).
    pub private_key: WorkerPrivateKey,
}

/// Private key held exclusively by `WorkerRemoteSigner` on the worker side.
#[derive(Clone)]
pub enum WorkerPrivateKey {
    Ed25519(Ed25519SigningKey),
    EcdsaP256(P256SigningKey),
}

impl WorkerPrivateKey {
    pub fn scheme(&self) -> crate::worker_signer::TlsSignatureScheme {
        match self {
            Self::Ed25519(_) => crate::worker_signer::TlsSignatureScheme::Ed25519,
            Self::EcdsaP256(_) => crate::worker_signer::TlsSignatureScheme::EcdsaSecp256r1Sha256,
        }
    }
}

/// Generates a self-signed Ed25519 certificate for `dns_name` (e.g. `"sandbox.test"`).
pub fn generate_ed25519_cert(dns_name: &str) -> GeneratedCertBundle {
    let mut rng = rand_core::OsRng;
    let signing_key = Ed25519SigningKey::generate(&mut rng);
    let pkcs8_der = signing_key
        .to_pkcs8_der()
        .expect("Ed25519 PKCS#8 DER encode");
    let pk_der = rustls_pki_types::PrivateKeyDer::Pkcs8(pkcs8_der.as_bytes().to_vec().into());
    let key_pair = KeyPair::from_der_and_sign_algo(&pk_der, &rcgen::PKCS_ED25519)
        .expect("rcgen Ed25519 key pair");

    let mut params = CertificateParams::new(vec![dns_name.to_owned()]).expect("cert params");
    params.distinguished_name.push(DnType::CommonName, dns_name);
    params.subject_alt_names.push(SanType::DnsName(
        dns_name.try_into().expect("valid DNS SAN"),
    ));
    let cert = params.self_signed(&key_pair).expect("self-sign Ed25519");

    GeneratedCertBundle {
        cert_der: cert.der().clone(),
        cert_pem: cert.pem(),
        private_key: WorkerPrivateKey::Ed25519(signing_key),
    }
}

/// Generates a self-signed ECDSA P-256 certificate for `dns_name`.
pub fn generate_ecdsa_p256_cert(dns_name: &str) -> GeneratedCertBundle {
    let mut rng = rand_core::OsRng;
    let signing_key = P256SigningKey::random(&mut rng);
    let pkcs8_der = signing_key.to_pkcs8_der().expect("P-256 PKCS#8 DER encode");
    let pk_der = rustls_pki_types::PrivateKeyDer::Pkcs8(pkcs8_der.as_bytes().to_vec().into());
    let key_pair = KeyPair::from_der_and_sign_algo(&pk_der, &rcgen::PKCS_ECDSA_P256_SHA256)
        .expect("rcgen P-256 key pair");

    let mut params = CertificateParams::new(vec![dns_name.to_owned()]).expect("cert params");
    params.distinguished_name.push(DnType::CommonName, dns_name);
    params.subject_alt_names.push(SanType::DnsName(
        dns_name.try_into().expect("valid DNS SAN"),
    ));
    let cert = params.self_signed(&key_pair).expect("self-sign P-256");

    GeneratedCertBundle {
        cert_der: cert.der().clone(),
        cert_pem: cert.pem(),
        private_key: WorkerPrivateKey::EcdsaP256(signing_key),
    }
}
