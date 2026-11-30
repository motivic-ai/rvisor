#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rustls::CertificateError;
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
    Ed25519KeyMaterial, FederatedTrustBundle, MtlsTcpAcceptor, MtlsTcpConnector,
    MtlsTransportError, ParsedCert, PeerPolicy, RevocationEntry, RevocationError, RevocationReason,
    RevocationStore, RevocationTarget, RotatingSvidStore, SignedRevocationList,
    SvidClientCertVerifier, SvidId, SvidRole, SvidRoleKind, SvidServerCertVerifier,
    TwoLoopAuthority, build_mtls_client_config_with_verifier,
    build_mtls_server_config_with_verifier, now_unix_secs,
};

const TEST_DOMAIN: &str = "rvisor.test";
const US_DOMAIN: &str = "region-us.rvisor.internal";
const EU_DOMAIN: &str = "region-eu.rvisor.internal";
const AP_DOMAIN: &str = "region-ap.rvisor.internal";

fn run_single_mtls_exchange(
    acceptor: MtlsTcpAcceptor,
    connector: MtlsTcpConnector,
) -> (
    Result<SvidId, MtlsTransportError>,
    Result<SvidId, MtlsTransportError>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local_addr");

    let server_thread = thread::spawn(move || {
        let (tcp, _) = listener.accept()?;
        let mut tls = acceptor.accept(tcp)?;
        let peer = tls.peer_svid().clone();
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf)?;
        assert_eq!(&buf, b"ping");
        tls.write_all(b"pong")?;
        tls.flush()?;
        Ok(peer)
    });

    let client_res = (|| -> Result<SvidId, MtlsTransportError> {
        let mut tls = connector.connect(addr, "localhost")?;
        let peer = tls.peer_svid().clone();
        tls.write_all(b"ping")?;
        tls.flush()?;
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf)?;
        assert_eq!(&buf, b"pong");
        Ok(peer)
    })();

    let server_res = server_thread.join().expect("server thread panicked");
    (server_res, client_res)
}

fn is_revoked_tls_error(err: &MtlsTransportError) -> bool {
    match err {
        MtlsTransportError::Tls(rustls::Error::InvalidCertificate(CertificateError::Revoked)) => {
            true
        }
        MtlsTransportError::Io(io_err) => {
            if let Some(inner) = io_err.get_ref()
                && let Some(rustls_err) = inner.downcast_ref::<rustls::Error>()
            {
                return matches!(
                    rustls_err,
                    rustls::Error::InvalidCertificate(CertificateError::Revoked)
                );
            }
            io_err.to_string().contains("Revoked")
        }
        _ => false,
    }
}

#[test]
fn live_mtls_spiffe_uri_revocation_rejects_revoked_worker_and_allows_other() {
    let now = now_unix_secs();
    let now_u64 = u64::try_from(now).expect("non-negative timestamp");
    let authority = TwoLoopAuthority::new(
        TEST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");

    let api_id = SvidId::from_role(TEST_DOMAIN, &SvidRole::api("us-west", "api-1")).unwrap();
    let worker_a_id =
        SvidId::from_role(TEST_DOMAIN, &SvidRole::worker("us-west", "worker-a")).unwrap();
    let worker_b_id =
        SvidId::from_role(TEST_DOMAIN, &SvidRole::worker("us-west", "worker-b")).unwrap();

    let api_leaf = authority
        .issue_leaf(&api_id, now - 30, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_a_leaf = authority
        .issue_leaf(&worker_a_id, now - 30, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_b_leaf = authority
        .issue_leaf(&worker_b_id, now - 30, DEFAULT_LEAF_TTL_SECS)
        .unwrap();

    let revocations = Arc::new(RevocationStore::new(TEST_DOMAIN));

    let server_verifier = Arc::new(
        SvidClientCertVerifier::new(
            authority.trust_bundle_store(),
            PeerPolicy::roles_in_trust_domain(TEST_DOMAIN, [SvidRoleKind::Worker]),
        )
        .with_revocation_store(Arc::clone(&revocations)),
    );
    let server_cfg = build_mtls_server_config_with_verifier(
        Arc::new(RotatingSvidStore::new(&api_leaf).unwrap()),
        server_verifier,
    )
    .unwrap();
    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));

    let client_verifier = Arc::new(SvidServerCertVerifier::new(
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TEST_DOMAIN, [SvidRoleKind::Api]),
    ));

    let worker_a_cfg = build_mtls_client_config_with_verifier(
        Arc::new(RotatingSvidStore::new(&worker_a_leaf).unwrap()),
        Arc::clone(&client_verifier),
    )
    .unwrap();
    let worker_a_conn =
        MtlsTcpConnector::new(worker_a_cfg).with_handshake_timeout(Duration::from_secs(5));

    let worker_b_cfg = build_mtls_client_config_with_verifier(
        Arc::new(RotatingSvidStore::new(&worker_b_leaf).unwrap()),
        client_verifier,
    )
    .unwrap();
    let worker_b_conn =
        MtlsTcpConnector::new(worker_b_cfg).with_handshake_timeout(Duration::from_secs(5));

    // 1. Both workers connect cleanly before revocation.
    let (srv, cli) = run_single_mtls_exchange(acceptor.clone(), worker_a_conn.clone());
    assert_eq!(srv.expect("server accepts worker-a"), worker_a_id);
    assert_eq!(cli.expect("worker-a accepts api"), api_id);

    let (srv, cli) = run_single_mtls_exchange(acceptor.clone(), worker_b_conn.clone());
    assert_eq!(srv.expect("server accepts worker-b"), worker_b_id);
    assert_eq!(cli.expect("worker-b accepts api"), api_id);

    // 2. Publish a SignedRevocationList revoking worker-a by SPIFFE URI.
    let crl = SignedRevocationList::sign_with_root(
        authority.active_root(),
        1,
        now_u64,
        now_u64 + 600,
        vec![RevocationEntry {
            target: RevocationTarget::SpiffeUri(worker_a_id.to_spiffe_uri()),
            reason: RevocationReason::WorkerReclaimed,
            revoked_at_unix_secs: now_u64,
            expires_at_unix_secs: None,
        }],
    )
    .expect("sign CRL with root CA");

    let bundle = authority.trust_bundle_store().current();
    revocations
        .apply_signed_list(&crl, &bundle, now_u64)
        .expect("apply signed revocation list");
    assert_eq!(revocations.current_sequence(), 1);
    assert_eq!(revocations.len(), 1);

    // 3. worker-a is now rejected with CertificateError::Revoked.
    let (srv, cli) = run_single_mtls_exchange(acceptor.clone(), worker_a_conn);
    let srv_err = srv.expect_err("revoked worker-a must be rejected by server");
    assert!(
        is_revoked_tls_error(&srv_err),
        "expected CertificateError::Revoked, got: {srv_err:?}"
    );
    assert!(cli.is_err(), "client handshake must fail after revocation");

    // 4. worker-b continues connecting without interruption.
    let (srv, cli) = run_single_mtls_exchange(acceptor, worker_b_conn);
    assert_eq!(srv.expect("server still accepts worker-b"), worker_b_id);
    assert_eq!(cli.expect("worker-b still accepts api"), api_id);
}

#[test]
fn live_mtls_server_revocation_rejected_by_client_verifier() {
    let now = now_unix_secs();
    let now_u64 = u64::try_from(now).unwrap();
    let authority = TwoLoopAuthority::new(
        TEST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();

    let api_id =
        SvidId::from_role(TEST_DOMAIN, &SvidRole::api("us-west", "api-compromised")).unwrap();
    let worker_id = SvidId::from_role(TEST_DOMAIN, &SvidRole::worker("us-west", "w-1")).unwrap();

    let api_leaf = authority
        .issue_leaf(&api_id, now - 30, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_leaf = authority
        .issue_leaf(&worker_id, now - 30, DEFAULT_LEAF_TTL_SECS)
        .unwrap();

    let client_revocations = Arc::new(RevocationStore::new(TEST_DOMAIN));
    client_revocations.revoke_local(RevocationEntry {
        target: RevocationTarget::SpiffeUri(api_id.to_spiffe_uri()),
        reason: RevocationReason::KeyCompromise,
        revoked_at_unix_secs: now_u64,
        expires_at_unix_secs: None,
    });

    let server_verifier = Arc::new(SvidClientCertVerifier::new(
        authority.trust_bundle_store(),
        PeerPolicy::any_in_trust_domain(TEST_DOMAIN),
    ));
    let server_cfg = build_mtls_server_config_with_verifier(
        Arc::new(RotatingSvidStore::new(&api_leaf).unwrap()),
        server_verifier,
    )
    .unwrap();

    let client_verifier = Arc::new(
        SvidServerCertVerifier::new(
            authority.trust_bundle_store(),
            PeerPolicy::any_in_trust_domain(TEST_DOMAIN),
        )
        .with_revocation_store(client_revocations),
    );
    let client_cfg = build_mtls_client_config_with_verifier(
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        client_verifier,
    )
    .unwrap();

    let (srv, cli) = run_single_mtls_exchange(
        MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5)),
        MtlsTcpConnector::new(client_cfg).with_handshake_timeout(Duration::from_secs(5)),
    );
    let cli_err = cli.expect_err("client must reject revoked server");
    assert!(
        is_revoked_tls_error(&cli_err),
        "expected CertificateError::Revoked on client, got: {cli_err:?}"
    );
    assert!(srv.is_err());
}

#[test]
fn cert_serial_revocation_rejects_old_leaf_and_recovers_after_rotation() {
    let now = now_unix_secs();
    let now_u64 = u64::try_from(now).unwrap();
    let authority = TwoLoopAuthority::new(
        TEST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();

    let api_id = SvidId::from_role(TEST_DOMAIN, &SvidRole::api("us-west", "api-1")).unwrap();
    let worker_id =
        SvidId::from_role(TEST_DOMAIN, &SvidRole::worker("us-west", "worker-rotate")).unwrap();

    let api_leaf = authority
        .issue_leaf(&api_id, now - 30, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let leaf_v1 = authority
        .issue_leaf(&worker_id, now - 30, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let leaf_v1_serial = ParsedCert::from_der(leaf_v1.cert_chain_der[0].as_ref())
        .unwrap()
        .serial;

    let worker_store = Arc::new(RotatingSvidStore::new(&leaf_v1).unwrap());
    let revocations = Arc::new(RevocationStore::new(TEST_DOMAIN));

    let server_verifier = Arc::new(
        SvidClientCertVerifier::new(
            authority.trust_bundle_store(),
            PeerPolicy::roles_in_trust_domain(TEST_DOMAIN, [SvidRoleKind::Worker]),
        )
        .with_revocation_store(Arc::clone(&revocations)),
    );
    let server_cfg = build_mtls_server_config_with_verifier(
        Arc::new(RotatingSvidStore::new(&api_leaf).unwrap()),
        server_verifier,
    )
    .unwrap();
    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));

    let client_verifier = Arc::new(SvidServerCertVerifier::new(
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TEST_DOMAIN, [SvidRoleKind::Api]),
    ));
    let client_cfg =
        build_mtls_client_config_with_verifier(Arc::clone(&worker_store), client_verifier).unwrap();
    let connector =
        MtlsTcpConnector::new(client_cfg).with_handshake_timeout(Duration::from_secs(5));

    // 1. Initial leaf_v1 connects cleanly.
    let (srv, cli) = run_single_mtls_exchange(acceptor.clone(), connector.clone());
    assert_eq!(srv.unwrap(), worker_id);
    assert_eq!(cli.unwrap(), api_id);

    // 2. Revoke only leaf_v1 by CertSerial.
    let crl = SignedRevocationList::sign_with_root(
        authority.active_root(),
        1,
        now_u64,
        now_u64 + 600,
        vec![RevocationEntry {
            target: RevocationTarget::CertSerial(leaf_v1_serial.clone()),
            reason: RevocationReason::Superseded,
            revoked_at_unix_secs: now_u64,
            expires_at_unix_secs: None,
        }],
    )
    .unwrap();
    revocations
        .apply_signed_list(&crl, &authority.trust_bundle_store().current(), now_u64)
        .unwrap();

    let (srv, cli) = run_single_mtls_exchange(acceptor.clone(), connector.clone());
    let srv_err = srv.expect_err("revoked leaf_v1 serial must be rejected");
    assert!(
        is_revoked_tls_error(&srv_err),
        "expected CertificateError::Revoked, got: {srv_err:?}"
    );
    assert!(cli.is_err());

    // 3. Rotate to a fresh leaf_v2 (same SPIFFE URI, new serial) -> handshake succeeds again!
    let leaf_v2 = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let leaf_v2_serial = ParsedCert::from_der(leaf_v2.cert_chain_der[0].as_ref())
        .unwrap()
        .serial;
    assert_ne!(leaf_v1_serial, leaf_v2_serial);

    worker_store.update(&leaf_v2).unwrap();

    let (srv, cli) = run_single_mtls_exchange(acceptor, connector);
    assert_eq!(srv.expect("rotated leaf_v2 must succeed"), worker_id);
    assert_eq!(cli.expect("client must complete handshake"), api_id);
}

#[test]
fn signed_list_rejects_rollback_forged_signature_stale_and_prunes_expired() {
    let now = 1_750_000_000u64;
    let authority = TwoLoopAuthority::new(
        TEST_DOMAIN,
        now as i64 - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let bundle = authority.trust_bundle_store().current();
    let store = RevocationStore::new(TEST_DOMAIN);
    assert!(store.is_empty());
    assert_eq!(store.current_sequence(), 0);

    let uri_expiring = format!("spiffe://{TEST_DOMAIN}/region/us-west/worker/expiring");
    let uri_permanent = format!("spiffe://{TEST_DOMAIN}/region/us-west/worker/permanent");

    // Sequence 0 is rejected as rollback against initial sequence 0.
    let seq0 =
        SignedRevocationList::sign_with_root(authority.active_root(), 0, now, now + 600, vec![])
            .unwrap();
    assert_eq!(
        store.apply_signed_list(&seq0, &bundle, now),
        Err(RevocationError::RollbackSequence {
            current: 0,
            incoming: 0,
        })
    );

    // Apply valid sequence 2 with one expiring entry and one permanent entry.
    let seq2 = SignedRevocationList::sign_with_root(
        authority.active_root(),
        2,
        now,
        now + 600,
        vec![
            RevocationEntry {
                target: RevocationTarget::SpiffeUri(uri_expiring.clone()),
                reason: RevocationReason::AdminEviction,
                revoked_at_unix_secs: now,
                expires_at_unix_secs: Some(now + 100),
            },
            RevocationEntry {
                target: RevocationTarget::SpiffeUri(uri_permanent.clone()),
                reason: RevocationReason::KeyCompromise,
                revoked_at_unix_secs: now,
                expires_at_unix_secs: None,
            },
        ],
    )
    .unwrap();
    store.apply_signed_list(&seq2, &bundle, now).unwrap();
    assert_eq!(store.current_sequence(), 2);
    assert_eq!(store.len(), 2);

    // Equal or lower sequence is rejected with RollbackSequence.
    let seq2_replay = SignedRevocationList::sign_with_root(
        authority.active_root(),
        2,
        now + 1,
        now + 600,
        vec![],
    )
    .unwrap();
    assert_eq!(
        store.apply_signed_list(&seq2_replay, &bundle, now + 1),
        Err(RevocationError::RollbackSequence {
            current: 2,
            incoming: 2,
        })
    );

    let seq1_old =
        SignedRevocationList::sign_with_root(authority.active_root(), 1, now, now + 600, vec![])
            .unwrap();
    assert_eq!(
        store.apply_signed_list(&seq1_old, &bundle, now),
        Err(RevocationError::RollbackSequence {
            current: 2,
            incoming: 1,
        })
    );

    // Forged signature (signed by untrusted key) is rejected with InvalidSignature.
    let rogue_key = Ed25519KeyMaterial::generate().unwrap();
    let forged =
        SignedRevocationList::sign_with_key(TEST_DOMAIN, 3, now, now + 600, vec![], &rogue_key)
            .unwrap();
    assert_eq!(
        store.apply_signed_list(&forged, &bundle, now),
        Err(RevocationError::InvalidSignature)
    );

    // Tampered list (mutated after signing) is rejected with InvalidSignature.
    let mut tampered =
        SignedRevocationList::sign_with_root(authority.active_root(), 3, now, now + 600, vec![])
            .unwrap();
    tampered.sequence = 4;
    assert_eq!(
        store.apply_signed_list(&tampered, &bundle, now),
        Err(RevocationError::InvalidSignature)
    );

    // Wrong trust domain is rejected with TrustDomainMismatch.
    let wrong_domain = SignedRevocationList::sign_with_key(
        "other.internal",
        3,
        now,
        now + 600,
        vec![],
        authority.active_root().key_material(),
    )
    .unwrap();
    assert_eq!(
        store.apply_signed_list(&wrong_domain, &bundle, now),
        Err(RevocationError::TrustDomainMismatch {
            expected: TEST_DOMAIN.to_owned(),
            actual: "other.internal".to_owned(),
        })
    );

    // Stale list (now > next_update) is rejected with StaleList.
    let stale =
        SignedRevocationList::sign_with_root(authority.active_root(), 3, now, now + 50, vec![])
            .unwrap();
    assert_eq!(
        store.apply_signed_list(&stale, &bundle, now + 51),
        Err(RevocationError::StaleList {
            next_update: now + 50,
            now: now + 51,
        })
    );

    // Before expiry, expiring entry is active; at expiry, auto-ignored and pruned.
    assert_eq!(
        store.is_revoked(&uri_expiring, b"", now + 99),
        Some(RevocationReason::AdminEviction)
    );
    assert_eq!(store.is_revoked(&uri_expiring, b"", now + 100), None);
    assert_eq!(
        store.is_revoked(&uri_permanent, b"", now + 100),
        Some(RevocationReason::KeyCompromise)
    );
    assert_eq!(store.prune_expired(now + 100), 1);
    assert_eq!(store.len(), 1);
    assert_eq!(store.prune_expired(now + 100), 0);

    // Intermediate CA signing + direct public key verification works.
    let inter_list = SignedRevocationList::sign_with_intermediate(
        authority.active_intermediate(),
        1,
        now,
        now + 300,
        vec![],
    )
    .unwrap();
    inter_list
        .verify_with_public_key(
            authority.active_intermediate().key_material().public_key(),
            TEST_DOMAIN,
            now,
        )
        .expect("intermediate-signed CRL verifies against intermediate public key");
}

#[test]
fn federated_trust_bundle_verifies_multi_domain_enforces_independent_revocations_and_rejects_unregistered()
 {
    let now = 1_750_000_000i64;
    let now_u64 = now as u64;

    let us_auth = TwoLoopAuthority::new(
        US_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let eu_auth = TwoLoopAuthority::new(
        EU_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let ap_auth = TwoLoopAuthority::new(
        AP_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();

    let us_worker_id =
        SvidId::from_role(US_DOMAIN, &SvidRole::worker("us-east-1", "w-us-1")).unwrap();
    let eu_worker_id =
        SvidId::from_role(EU_DOMAIN, &SvidRole::worker("eu-west-1", "w-eu-1")).unwrap();
    let ap_worker_id =
        SvidId::from_role(AP_DOMAIN, &SvidRole::worker("ap-south-1", "w-ap-1")).unwrap();

    let us_leaf = us_auth
        .issue_leaf(&us_worker_id, now - 10, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let eu_leaf = eu_auth
        .issue_leaf(&eu_worker_id, now - 10, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let ap_leaf = ap_auth
        .issue_leaf(&ap_worker_id, now - 10, DEFAULT_LEAF_TTL_SECS)
        .unwrap();

    let us_revocations = Arc::new(RevocationStore::new(US_DOMAIN));
    let eu_revocations = Arc::new(RevocationStore::new(EU_DOMAIN));

    let federated = FederatedTrustBundle::new();
    federated.register_domain(
        US_DOMAIN,
        us_auth.trust_bundle_store(),
        Some(Arc::clone(&us_revocations)),
    );
    federated.register_domain(
        EU_DOMAIN,
        eu_auth.trust_bundle_store(),
        Some(Arc::clone(&eu_revocations)),
    );

    assert_eq!(
        federated.domains(),
        vec![EU_DOMAIN.to_owned(), US_DOMAIN.to_owned()]
    );
    assert!(federated.trust_bundle_for(US_DOMAIN).is_some());
    assert!(federated.trust_bundle_for(EU_DOMAIN).is_some());
    assert!(federated.trust_bundle_for(AP_DOMAIN).is_none());
    assert!(federated.revocation_store_for(US_DOMAIN).is_some());
    assert!(federated.revocation_store_for(EU_DOMAIN).is_some());

    // Merged trust bundle contains both domains' root anchors.
    let merged = federated.merged_trust_bundle();
    assert_eq!(merged.anchors().len(), 2);

    // Peers in both registered domains verify cleanly.
    let us_verified = federated
        .verify_federated_peer(
            us_leaf.cert_chain_der[0].as_ref(),
            &[us_leaf.cert_chain_der[1].as_ref()],
            now,
        )
        .expect("US peer verifies");
    assert_eq!(us_verified, us_worker_id);

    let eu_verified = federated
        .verify_federated_peer(
            eu_leaf.cert_chain_der[0].as_ref(),
            &[eu_leaf.cert_chain_der[1].as_ref()],
            now,
        )
        .expect("EU peer verifies");
    assert_eq!(eu_verified, eu_worker_id);

    // Unregistered third domain is rejected.
    let ap_err = federated
        .verify_federated_peer(
            ap_leaf.cert_chain_der[0].as_ref(),
            &[ap_leaf.cert_chain_der[1].as_ref()],
            now,
        )
        .expect_err("unregistered AP domain must be rejected");
    assert!(
        ap_err.to_string().contains("unregistered trust domain"),
        "unexpected error: {ap_err}"
    );

    // Revoking US peer via US SignedRevocationList rejects US peer only; EU remains valid.
    let us_crl = SignedRevocationList::sign_with_root(
        us_auth.active_root(),
        1,
        now_u64,
        now_u64 + 600,
        vec![RevocationEntry {
            target: RevocationTarget::SpiffeUri(us_worker_id.to_spiffe_uri()),
            reason: RevocationReason::KeyCompromise,
            revoked_at_unix_secs: now_u64,
            expires_at_unix_secs: None,
        }],
    )
    .unwrap();
    us_revocations
        .apply_signed_list(&us_crl, &us_auth.trust_bundle_store().current(), now_u64)
        .unwrap();

    let us_serial = ParsedCert::from_der(us_leaf.cert_chain_der[0].as_ref())
        .unwrap()
        .serial;
    let eu_serial = ParsedCert::from_der(eu_leaf.cert_chain_der[0].as_ref())
        .unwrap()
        .serial;

    assert_eq!(
        federated.check_revoked(
            US_DOMAIN,
            &us_worker_id.to_spiffe_uri(),
            &us_serial,
            now_u64,
        ),
        Err(RevocationError::PeerRevoked {
            target: RevocationTarget::SpiffeUri(us_worker_id.to_spiffe_uri()),
            reason: RevocationReason::KeyCompromise,
        })
    );
    assert_eq!(
        federated.check_revoked(
            EU_DOMAIN,
            &eu_worker_id.to_spiffe_uri(),
            &eu_serial,
            now_u64,
        ),
        Ok(())
    );

    assert!(
        federated
            .verify_federated_peer(
                us_leaf.cert_chain_der[0].as_ref(),
                &[us_leaf.cert_chain_der[1].as_ref()],
                now,
            )
            .is_err()
    );
    assert_eq!(
        federated
            .verify_federated_peer(
                eu_leaf.cert_chain_der[0].as_ref(),
                &[eu_leaf.cert_chain_der[1].as_ref()],
                now,
            )
            .expect("EU peer unaffected by US revocation"),
        eu_worker_id
    );

    // Removing EU domain revokes federation trust for EU immediately.
    assert!(federated.remove_domain(EU_DOMAIN));
    assert!(!federated.remove_domain(EU_DOMAIN));
    assert_eq!(federated.domains(), vec![US_DOMAIN.to_owned()]);
    assert!(
        federated
            .verify_federated_peer(
                eu_leaf.cert_chain_der[0].as_ref(),
                &[eu_leaf.cert_chain_der[1].as_ref()],
                now,
            )
            .is_err()
    );
}
