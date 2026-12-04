use std::sync::Arc;

use rustls_pki_types::{CertificateDer, ServerName};

use super::*;

#[test]
fn ephemeral_ca_generates_distinct_cas_and_valid_pem() {
    let ca1 = EphemeralCa::generate().unwrap();
    let ca2 = EphemeralCa::generate().unwrap();

    assert_ne!(ca1.subject_cn(), ca2.subject_cn());
    assert_ne!(ca1.ca_cert_der(), ca2.ca_cert_der());
    assert!(
        ca1.ca_cert_pem()
            .starts_with("-----BEGIN CERTIFICATE-----\n")
    );
    assert!(ca1.ca_cert_pem().ends_with("-----END CERTIFICATE-----\n"));

    let dbg = format!("{ca1:?}");
    assert!(dbg.contains("[REDACTED]"));
}

#[test]
fn leaf_cert_verifies_under_rustls_ring_provider_for_dns_and_ip() {
    let ca = EphemeralCa::generate().unwrap();

    // Test DNS SAN leaf cert + ServerConfig + ClientConfig handshake in-memory.
    let (server_cfg, _) = ca.build_leaf_server_config("api.allowed.test").unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(ca.ca_cert_der().to_vec()))
        .expect("CA cert must parse into RootCertStore");

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let client_cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );

    let server_name = ServerName::try_from("api.allowed.test".to_owned()).unwrap();
    let mut client = rustls::ClientConnection::new(Arc::clone(&client_cfg), server_name).unwrap();
    let mut server = rustls::ServerConnection::new(server_cfg).unwrap();

    complete_tls_handshake(&mut client, &mut server);
    assert!(!client.is_handshaking());
    assert!(!server.is_handshaking());

    // Wrong hostname must fail verification.
    let (server_cfg2, _) = ca.build_leaf_server_config("api.allowed.test").unwrap();
    let wrong_name = ServerName::try_from("other.allowed.test".to_owned()).unwrap();
    let mut client2 = rustls::ClientConnection::new(Arc::clone(&client_cfg), wrong_name).unwrap();
    let mut server2 = rustls::ServerConnection::new(server_cfg2).unwrap();
    assert!(try_tls_handshake(&mut client2, &mut server2).is_err());

    // IP SAN leaf cert must also verify cleanly.
    let (ip_server_cfg, _) = ca.build_leaf_server_config("127.0.0.1").unwrap();
    let ip_name = ServerName::try_from("127.0.0.1".to_owned()).unwrap();
    let mut ip_client = rustls::ClientConnection::new(client_cfg, ip_name).unwrap();
    let mut ip_server = rustls::ServerConnection::new(ip_server_cfg).unwrap();
    complete_tls_handshake(&mut ip_client, &mut ip_server);
}

#[test]
fn leaf_from_other_ca_is_rejected_by_sandbox_a_ca() {
    let ca_a = EphemeralCa::generate().unwrap();
    let ca_b = EphemeralCa::generate().unwrap();

    let (server_cfg_b, _) = ca_b.build_leaf_server_config("api.allowed.test").unwrap();

    let mut roots_a = rustls::RootCertStore::empty();
    roots_a
        .add(CertificateDer::from(ca_a.ca_cert_der().to_vec()))
        .unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let client_cfg_a = Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots_a)
            .with_no_client_auth(),
    );

    let server_name = ServerName::try_from("api.allowed.test".to_owned()).unwrap();
    let mut client = rustls::ClientConnection::new(client_cfg_a, server_name).unwrap();
    let mut server = rustls::ServerConnection::new(server_cfg_b).unwrap();
    assert!(try_tls_handshake(&mut client, &mut server).is_err());
}

#[test]
fn minted_leaf_debug_redacts_private_key() {
    let ca = EphemeralCa::generate().unwrap();
    let leaf = ca.issue_leaf("api.example.com").unwrap();
    let dbg = format!("{leaf:?}");
    assert!(dbg.contains("[REDACTED]"));
}

#[test]
fn unix_secs_to_utc_known_dates() {
    assert_eq!(unix_secs_to_utc(0), (1970, 1, 1, 0, 0, 0));
    assert_eq!(unix_secs_to_utc(1_700_000_000), (2023, 11, 14, 22, 13, 20));
    assert_eq!(unix_secs_to_utc(2_524_608_000), (2050, 1, 1, 0, 0, 0));
}

fn complete_tls_handshake(
    client: &mut rustls::ClientConnection,
    server: &mut rustls::ServerConnection,
) {
    try_tls_handshake(client, server).expect("in-memory TLS handshake must succeed");
}

fn try_tls_handshake(
    client: &mut rustls::ClientConnection,
    server: &mut rustls::ServerConnection,
) -> Result<(), rustls::Error> {
    let mut c2s = Vec::new();
    let mut s2c = Vec::new();
    for _ in 0..16 {
        if !client.is_handshaking() && !server.is_handshaking() {
            return Ok(());
        }
        c2s.clear();
        let _ = client.write_tls(&mut c2s);
        if !c2s.is_empty() {
            let mut slice = c2s.as_slice();
            let _ = server.read_tls(&mut slice);
            server.process_new_packets()?;
        }
        s2c.clear();
        let _ = server.write_tls(&mut s2c);
        if !s2c.is_empty() {
            let mut slice = s2c.as_slice();
            let _ = client.read_tls(&mut slice);
            client.process_new_packets()?;
        }
    }
    Ok(())
}
