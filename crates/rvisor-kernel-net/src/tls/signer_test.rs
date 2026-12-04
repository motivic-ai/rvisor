use super::*;
use ring::signature::{ECDSA_P256_SHA256_ASN1, ED25519, UnparsedPublicKey};

#[test]
fn domain_separation_enforced_strictly() {
    let mut valid_256 = TLS13_SERVER_VERIFY_PREFIX.to_vec();
    valid_256.extend_from_slice(&[0x11; 32]);
    assert_eq!(validate_tls13_server_verify_payload(&valid_256), Ok(()));

    let mut valid_384 = TLS13_SERVER_VERIFY_PREFIX.to_vec();
    valid_384.extend_from_slice(&[0x22; 48]);
    assert_eq!(validate_tls13_server_verify_payload(&valid_384), Ok(()));

    // Wrong length
    assert_eq!(
        validate_tls13_server_verify_payload(&valid_256[..129]),
        Err(RemoteSignError::InvalidSigningContext)
    );
    // Client CertificateVerify prefix must be rejected by server signer!
    let mut client_ctx = [0x20u8; 98];
    let ctx = b"TLS 1.3, client CertificateVerify\x00";
    client_ctx[64..64 + ctx.len()].copy_from_slice(ctx);
    let mut bad = client_ctx.to_vec();
    bad.extend_from_slice(&[0x11; 32]);
    assert_eq!(
        validate_tls13_server_verify_payload(&bad),
        Err(RemoteSignError::InvalidSigningContext)
    );
}

#[test]
fn worker_signer_verifies_ed25519_and_p256_signatures() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
    let ed = WorkerPrivateKey::generate_ed25519().unwrap();
    let ed_pub = ed.public_key_bytes().to_vec();
    let p256 = WorkerPrivateKey::generate_ecdsa_p256().unwrap();
    let p256_pub = p256.public_key_bytes().to_vec();

    let job = JobId::new(1, 7);
    worker.register_key(job, CertId(1), ed);
    worker.register_key(job, CertId(2), p256);

    let mut payload = TLS13_SERVER_VERIFY_PREFIX.to_vec();
    payload.extend_from_slice(&[0xAB; 32]);

    let ed_sig = worker
        .sign_certificate_verify(job, CertId(1), TlsSignatureScheme::Ed25519, &payload)
        .unwrap();
    UnparsedPublicKey::new(&ED25519, &ed_pub)
        .verify(&payload, &ed_sig)
        .unwrap();

    let p256_sig = worker
        .sign_certificate_verify(
            job,
            CertId(2),
            TlsSignatureScheme::EcdsaSecp256r1Sha256,
            &payload,
        )
        .unwrap();
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &p256_pub)
        .verify(&payload, &p256_sig)
        .unwrap();

    // Scheme mismatch rejected
    assert_eq!(
        worker.sign_certificate_verify(
            job,
            CertId(1),
            TlsSignatureScheme::EcdsaSecp256r1Sha256,
            &payload
        ),
        Err(RemoteSignError::SchemeMismatch)
    );
}

#[cfg(unix)]
#[test]
fn uds_signer_server_prunes_finished_handles_and_uses_tls_temp_prefix() {
    let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
    let server = UnixSocketRemoteSignerServer::start_in_temp_dir(worker).unwrap();
    let path_str = server.socket_path().to_string_lossy();
    assert!(
        path_str.contains("rvisor-tls-signer-"),
        "unexpected temp dir prefix: {path_str}"
    );
    assert!(
        !path_str.contains("rvisor-t9-signer-"),
        "milestone jargon must not appear in temp dir prefix: {path_str}"
    );

    // Open and immediately close 20 sequential connections; pruning must keep
    // retained JoinHandles well below total historical connections.
    for _ in 0..20 {
        let client = server.connect_client().unwrap();
        drop(client);
        thread::sleep(Duration::from_millis(2));
    }
    // One more connect triggers pruning of prior finished handles.
    let last = server.connect_client().unwrap();
    drop(last);
    thread::sleep(Duration::from_millis(10));
    let retained = server.client_threads.lock().unwrap().len();
    assert!(
        retained <= 4,
        "finished JoinHandles should be pruned, found {retained} retained"
    );
}
