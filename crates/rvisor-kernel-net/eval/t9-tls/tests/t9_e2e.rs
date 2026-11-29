#![forbid(unsafe_code)]

//! Comprehensive end-to-end verification tests for rvisor Package T9 (TLS 1.3 warden/worker split).
//!
//! Covers:
//! 1. Candidate A (`rustls 0.23` + remote signer + `dangerous_extract_secrets` / `dangerous_into_kernel_connection`)
//!    with Ed25519 and ECDSA P-256, all 3 TLS 1.3 suites, `send_tls13_tickets = 0`, and all extraction edge cases.
//! 2. Candidate B / Option A2 (minimal custom RFC 8446 TLS 1.3 server + direct serializable record layer).
//! 3. Live migration / blue-green upgrade (with D11.1 rollback invariant) across transient snapshots.
//! 4. RFC 8446 §4.6.3 `KeyUpdate` before & after transient snapshot/restore (proving A1 limitation & A2 support).
//! 5. Durable snapshot secret stripping & zeroization preventing `(key, seq)` reuse.
//! 6. Mid-handshake freeze bound (both fast completion and clean timeout reset).
//! 7. Worker remote signer key isolation, domain separation, dedicated queue, and per-sandbox rate limiting (B:F4.3).
//! 8. Per-port `PortTlsPolicy::{Terminate, Passthrough}` with PROXY v2 preamble stripping (B:F4.2).
//! 9. Live interoperability with host `openssl s_client` (handshake, live migration, and post-migration `KeyUpdate`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls::server::UnbufferedServerConnection;
use rustls::{ClientConnection, ServerConnection};
use rustls_pki_types::ServerName;

use t9_tls_eval::certs::{generate_ecdsa_p256_cert, generate_ed25519_cert};
use t9_tls_eval::crypto_backend::{AeadBackend, Tls13CipherSuite, derive_traffic_key_and_iv};
use t9_tls_eval::custom_tls13::{
    CustomTls13Config, CustomTls13ServerHandshake, EcdheBackend, handshake_custom_tls13_in_memory,
};
use t9_tls_eval::ingress::{
    FreezeHandshakeOutcome, IngressMode, PortTlsPolicy, StandbyTlsConnection, WardenIngressRouter,
    freeze_mid_handshake_with_bound, tcp_read_decrypted_app_data,
};
use t9_tls_eval::proxy_v2::encode_proxy_v2;
use t9_tls_eval::record_layer::{
    DecryptedRecord, KeyUpdateRequest, RecordLayerError, SerializableTls13State, SnapshotKind,
    Tls13RecordLayer, TlsConnStatus,
};
use t9_tls_eval::rustls_candidate::{
    CapturingKeyLog, RustlsProvider, build_rustls_client_config, build_rustls_server_config,
    client_decrypt, client_encrypt, drive_unbuffered_rustls_to_record_layer,
    extract_unbuffered_rustls, extracted_secrets_to_state, handshake_rustls_buffered_in_memory,
};
use t9_tls_eval::worker_signer::{
    CertId, PerSandboxRateLimit, RemoteSignError, RemoteSignerClient, SandboxId,
    TLS13_SERVER_VERIFY_PREFIX, TlsSignatureScheme, UnixSocketRemoteSignerServer,
    WorkerRemoteSigner,
};

/// Shared-machine-safe RAII child process guard: always kills and reaps child on Drop.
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

/// Shared-machine-safe unique temporary directory cleaned up on Drop.
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// ===========================================================================
// 1. Option A1 (rustls 0.23) remote signer (Ed25519 & P-256), UDS IPC, 0 tickets
// ===========================================================================

#[test]
fn test_a1_rustls_remote_signer_ed25519_and_p256_all_suites_and_zero_tickets() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit {
        burst: 100,
        per_second: 1000.0,
        max_queue_depth: 128,
    });
    let uds = UnixSocketRemoteSignerServer::start(Arc::clone(&worker)).expect("start UDS signer");

    let ed_bundle = generate_ed25519_cert("ed25519.sandbox.test");
    let p256_bundle = generate_ecdsa_p256_cert("p256.sandbox.test");

    let sb_ed = SandboxId(101);
    let sb_p256 = SandboxId(102);
    let cert_ed = CertId(1);
    let cert_p256 = CertId(2);
    worker.register_key(sb_ed, cert_ed, ed_bundle.private_key.clone());
    worker.register_key(sb_p256, cert_p256, p256_bundle.private_key.clone());

    let suites = [
        Tls13CipherSuite::Aes128GcmSha256,
        Tls13CipherSuite::Aes256GcmSha384,
        Tls13CipherSuite::ChaCha20Poly1305Sha256,
    ];

    let mut expected_signs = 0u64;

    for provider in [RustlsProvider::AwsLcRs, RustlsProvider::Ring] {
        for &suite in &suites {
            // Test Ed25519 over in-process channel
            {
                let signer: Arc<dyn RemoteSignerClient> =
                    Arc::new(worker.channel_client(sb_ed, cert_ed, TlsSignatureScheme::Ed25519));
                let srv_cfg = build_rustls_server_config(
                    provider,
                    vec![ed_bundle.cert_der.clone()],
                    signer,
                    None,
                );
                let cli_cfg =
                    build_rustls_client_config(provider, ed_bundle.cert_der.clone(), Some(suite));

                let (mut client, mut record_layer, pre) = handshake_rustls_buffered_in_memory(
                    srv_cfg,
                    cli_cfg,
                    "ed25519.sandbox.test",
                    provider.aead_backend(),
                )
                .expect("rustls Ed25519 handshake");
                assert!(pre.is_empty());
                expected_signs += 1;
                assert_eq!(worker.signed_count(), expected_signs);
                assert_eq!(record_layer.cipher_suite(), Some(suite));
                // Verify send_tls13_tickets = 0 => tx write_seq must be 0 (no NST records sent!)
                assert_eq!(record_layer.write_seq(), 0);
                assert_eq!(record_layer.read_seq(), 0);

                // Verify bidirectional encryption works immediately after secret extraction
                let wire = client_encrypt(&mut client, b"ping-ed25519");
                record_layer.push_rx_ciphertext(&wire);
                assert_eq!(
                    record_layer.try_decrypt_next().unwrap(),
                    Some(DecryptedRecord::ApplicationData(b"ping-ed25519".to_vec()))
                );
                let reply_wire = record_layer.encrypt_app_data(b"pong-ed25519").unwrap();
                assert_eq!(
                    client_decrypt(&mut client, &reply_wire).unwrap(),
                    b"pong-ed25519"
                );
            }

            // Test ECDSA P-256 over real Unix domain socket IPC
            {
                let signer: Arc<dyn RemoteSignerClient> = Arc::new(
                    uds.connect_client(
                        sb_p256,
                        cert_p256,
                        TlsSignatureScheme::EcdsaSecp256r1Sha256,
                    )
                    .expect("connect UDS client"),
                );
                let srv_cfg = build_rustls_server_config(
                    provider,
                    vec![p256_bundle.cert_der.clone()],
                    signer,
                    None,
                );
                let cli_cfg =
                    build_rustls_client_config(provider, p256_bundle.cert_der.clone(), Some(suite));

                let (mut client, mut record_layer, pre) = handshake_rustls_buffered_in_memory(
                    srv_cfg,
                    cli_cfg,
                    "p256.sandbox.test",
                    provider.aead_backend(),
                )
                .expect("rustls P-256 UDS handshake");
                assert!(pre.is_empty());
                expected_signs += 1;
                assert_eq!(worker.signed_count(), expected_signs);
                assert_eq!(record_layer.write_seq(), 0);

                let wire = client_encrypt(&mut client, b"ping-p256-uds");
                record_layer.push_rx_ciphertext(&wire);
                assert_eq!(
                    record_layer.try_decrypt_next().unwrap(),
                    Some(DecryptedRecord::ApplicationData(b"ping-p256-uds".to_vec()))
                );
                let reply_wire = record_layer.encrypt_app_data(b"pong-p256-uds").unwrap();
                assert_eq!(
                    client_decrypt(&mut client, &reply_wire).unwrap(),
                    b"pong-p256-uds"
                );
            }
        }
    }
}

// ===========================================================================
// 2. Empirical verification of rustls secret extraction edge cases & KeyUpdate
// ===========================================================================

#[test]
fn test_a1_rustls_extraction_edge_cases_buffered_vs_unbuffered_and_key_update_gap() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit::default());
    let cert = generate_ed25519_cert("edge.sandbox.test");
    worker.register_key(SandboxId(200), CertId(1), cert.private_key.clone());

    let signer: Arc<dyn RemoteSignerClient> =
        Arc::new(worker.channel_client(SandboxId(200), CertId(1), TlsSignatureScheme::Ed25519));

    // --- 2a: Buffered ServerConnection with [Finished][AppData1][partial AppData2] ---
    // Empirically proves that buffered ServerConnection silently loses trailing partial
    // ciphertext trapped inside its private `deframer_buffer` when `dangerous_extract_secrets`
    // consumes `self`!
    {
        let srv_cfg = build_rustls_server_config(
            RustlsProvider::AwsLcRs,
            vec![cert.cert_der.clone()],
            Arc::clone(&signer),
            None,
        );
        let cli_cfg = build_rustls_client_config(
            RustlsProvider::AwsLcRs,
            cert.cert_der.clone(),
            Some(Tls13CipherSuite::Aes128GcmSha256),
        );

        let mut client = ClientConnection::new(
            cli_cfg,
            ServerName::try_from("edge.sandbox.test".to_owned()).unwrap(),
        )
        .unwrap();
        let mut server = ServerConnection::new(srv_cfg).unwrap();

        // Flight 1: ClientHello -> ServerHello..Finished
        let mut c2s = Vec::new();
        client.write_tls(&mut c2s).unwrap();
        server.read_tls(&mut c2s.as_slice()).unwrap();
        server.process_new_packets().unwrap();

        let mut s2c = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut s2c).unwrap();
        }
        client.read_tls(&mut s2c.as_slice()).unwrap();
        client.process_new_packets().unwrap();

        // Flight 2: Client emits Finished + pipelines AppData1 + AppData2 in same TCP burst!
        let mut fin_and_early = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut fin_and_early).unwrap();
        }
        let app1 = client_encrypt(&mut client, b"early-app-data-1");
        let app2 = client_encrypt(&mut client, b"early-app-data-2-split-record");

        // Feed [Finished][AppData1][first 10 bytes of AppData2] into buffered ServerConnection
        let mut burst = fin_and_early;
        burst.extend_from_slice(&app1);
        burst.extend_from_slice(&app2[..10]);
        let mut slice: &[u8] = &burst;
        while !slice.is_empty() {
            server.read_tls(&mut slice).unwrap();
        }
        let io_state = server.process_new_packets().unwrap();
        assert!(!server.is_handshaking());
        assert_eq!(
            io_state.plaintext_bytes_to_read(),
            b"early-app-data-1".len()
        );

        // Must manually drain server.reader() before extracting, or early-app-data-1 is ALSO lost!
        let mut early_plain = vec![0u8; io_state.plaintext_bytes_to_read()];
        server.reader().read_exact(&mut early_plain).unwrap();
        assert_eq!(early_plain, b"early-app-data-1");

        // Extract secrets: note rx_seq == 1 (accurate!), BUT the 10-byte prefix of AppData2
        // trapped in `server.deframer_buffer` is silently dropped when `server` is consumed!
        let extracted = server.dangerous_extract_secrets().unwrap();
        assert_eq!(extracted.rx.0, 1);
        assert_eq!(extracted.tx.0, 0);

        let state = extracted_secrets_to_state(&extracted);
        let mut layer = Tls13RecordLayer::from_state(state, AeadBackend::AwsLcRs).unwrap();
        // Feeding only the remaining tail &app2[10..] fails because &app2[..10] was lost!
        layer.push_rx_ciphertext(&app2[10..]);
        assert!(
            matches!(
                layer.try_decrypt_next(),
                Err(RecordLayerError::DecodeError(_))
                    | Err(RecordLayerError::RecordOverflow)
                    | Ok(None)
            ),
            "buffered ServerConnection dropped the 10-byte partial record prefix"
        );
    }

    // --- 2b: UnbufferedServerConnection preserves trailing partial ciphertext cleanly! ---
    {
        let srv_cfg = build_rustls_server_config(
            RustlsProvider::AwsLcRs,
            vec![cert.cert_der.clone()],
            Arc::clone(&signer),
            None,
        );
        let cli_cfg = build_rustls_client_config(
            RustlsProvider::AwsLcRs,
            cert.cert_der.clone(),
            Some(Tls13CipherSuite::Aes128GcmSha256),
        );

        let mut client = ClientConnection::new(
            cli_cfg,
            ServerName::try_from("edge.sandbox.test".to_owned()).unwrap(),
        )
        .unwrap();
        let mut server = UnbufferedServerConnection::new(srv_cfg).unwrap();

        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();
        let mut early_plain = Vec::new();

        client.write_tls(&mut incoming).unwrap();
        assert!(
            !drive_unbuffered_rustls_to_record_layer(
                &mut server,
                &mut incoming,
                &mut outgoing,
                &mut early_plain,
            )
            .unwrap()
        );
        client.read_tls(&mut outgoing.as_slice()).unwrap();
        client.process_new_packets().unwrap();
        outgoing.clear();

        // Client sends [Finished][AppData1][first 10 bytes of AppData2]
        while client.wants_write() {
            client.write_tls(&mut incoming).unwrap();
        }
        let app1 = client_encrypt(&mut client, b"early-app-data-1");
        let app2 = client_encrypt(&mut client, b"early-app-data-2-split-record");
        incoming.extend_from_slice(&app1);
        incoming.extend_from_slice(&app2[..10]);

        let done = drive_unbuffered_rustls_to_record_layer(
            &mut server,
            &mut incoming,
            &mut outgoing,
            &mut early_plain,
        )
        .unwrap();
        assert!(done);
        assert_eq!(early_plain, b"early-app-data-1");
        // The 10-byte partial ciphertext of AppData2 is PRESERVED intact in `incoming`!
        assert_eq!(incoming, app2[..10]);

        let mut out =
            extract_unbuffered_rustls(server, early_plain, incoming, AeadBackend::AwsLcRs).unwrap();
        assert_eq!(out.extracted_rx_seq, 1);
        assert_eq!(out.extracted_tx_seq, 0);

        // Append remaining bytes of AppData2 -> decrypts cleanly with zero data loss!
        out.record_layer.push_rx_ciphertext(&app2[10..]);
        assert_eq!(
            out.record_layer.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::ApplicationData(
                b"early-app-data-2-split-record".to_vec()
            ))
        );

        // --- 2c: Prove Option A1 CANNOT process RFC 8446 KeyUpdate after extraction! ---
        assert!(!out.record_layer.has_traffic_secrets());
        client.refresh_traffic_keys().unwrap();
        let mut ku_wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut ku_wire).unwrap();
        }
        out.record_layer.push_rx_ciphertext(&ku_wire);
        assert_eq!(
            out.record_layer.try_decrypt_next(),
            Err(RecordLayerError::KeyUpdateUnsupportedWithoutTrafficSecrets),
            "rustls ExtractedSecrets exports only (key, iv), not application_traffic_secret, so KeyUpdate MUST fail"
        );
    }

    // --- 2d: KeyLog workaround & its pipelined KeyUpdate pitfall ---
    {
        let key_log = CapturingKeyLog::new();
        let srv_cfg = build_rustls_server_config(
            RustlsProvider::AwsLcRs,
            vec![cert.cert_der.clone()],
            Arc::clone(&signer),
            Some(key_log.clone()),
        );
        let cli_cfg = build_rustls_client_config(
            RustlsProvider::AwsLcRs,
            cert.cert_der.clone(),
            Some(Tls13CipherSuite::Aes128GcmSha256),
        );

        let mut client = ClientConnection::new(
            cli_cfg,
            ServerName::try_from("edge.sandbox.test".to_owned()).unwrap(),
        )
        .unwrap();
        let mut server = UnbufferedServerConnection::new(srv_cfg).unwrap();

        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();
        let mut early = Vec::new();

        client.write_tls(&mut incoming).unwrap();
        drive_unbuffered_rustls_to_record_layer(
            &mut server,
            &mut incoming,
            &mut outgoing,
            &mut early,
        )
        .unwrap();
        client.read_tls(&mut outgoing.as_slice()).unwrap();
        client.process_new_packets().unwrap();
        outgoing.clear();

        // Client pipelines [Finished][KeyUpdate(update_requested)] in one flight BEFORE extraction!
        while client.wants_write() {
            client.write_tls(&mut incoming).unwrap();
        }
        client.refresh_traffic_keys().unwrap();
        while client.wants_write() {
            client.write_tls(&mut incoming).unwrap();
        }

        let done = drive_unbuffered_rustls_to_record_layer(
            &mut server,
            &mut incoming,
            &mut outgoing,
            &mut early,
        )
        .unwrap();
        assert!(done);

        let (extracted, _) = server.dangerous_into_kernel_connection().unwrap();
        let extracted_state = extracted_secrets_to_state(&extracted);

        // KeyLog ONLY captured *_TRAFFIC_SECRET_0, whereas rustls already ratcheted to gen-1!
        let (_cr, kl_client_sec0, _kl_server_sec0) = key_log
            .take_only_traffic_secrets()
            .expect("KeyLog captured gen-0");
        let (derived_key0, klen, derived_iv0) =
            derive_traffic_key_and_iv(Tls13CipherSuite::Aes128GcmSha256, kl_client_sec0.as_slice());
        assert_ne!(
            &derived_key0[..klen as usize],
            &extracted_state.rx_key[..klen as usize],
            "KeyLog captured stale gen-0 secret while rustls already processed pipelined KeyUpdate to gen-1!"
        );
        assert_ne!(derived_iv0, extracted_state.rx_iv);
    }
}

// ===========================================================================
// 3. Live migration / blue-green upgrade (Option A1 & Option A2, D11.1 rollback)
// ===========================================================================

#[test]
fn test_live_migration_and_blue_green_upgrade_option_a1_and_a2() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit {
        burst: 100,
        per_second: 1000.0,
        max_queue_depth: 128,
    });
    let ed_cert = generate_ed25519_cert("migrate-ed.sandbox.test");
    let p256_cert = generate_ecdsa_p256_cert("migrate-p256.sandbox.test");
    worker.register_key(SandboxId(301), CertId(1), ed_cert.private_key.clone());
    worker.register_key(SandboxId(302), CertId(2), p256_cert.private_key.clone());

    // 3a: Option A1 live migration via 216-byte full binary row
    {
        let signer: Arc<dyn RemoteSignerClient> =
            Arc::new(worker.channel_client(SandboxId(301), CertId(1), TlsSignatureScheme::Ed25519));
        let srv_cfg = build_rustls_server_config(
            RustlsProvider::AwsLcRs,
            vec![ed_cert.cert_der.clone()],
            signer,
            None,
        );
        let cli_cfg = build_rustls_client_config(
            RustlsProvider::AwsLcRs,
            ed_cert.cert_der.clone(),
            Some(Tls13CipherSuite::Aes128GcmSha256),
        );
        let (mut client, mut old_warden, _) = handshake_rustls_buffered_in_memory(
            srv_cfg,
            cli_cfg,
            "migrate-ed.sandbox.test",
            AeadBackend::AwsLcRs,
        )
        .unwrap();

        // Exchange 3 messages pre-migration
        for i in 0..3 {
            let msg = format!("a1-pre-{i}");
            let w = client_encrypt(&mut client, msg.as_bytes());
            old_warden.push_rx_ciphertext(&w);
            assert_eq!(
                old_warden.try_decrypt_next().unwrap(),
                Some(DecryptedRecord::ApplicationData(msg.into_bytes()))
            );
            let resp = format!("a1-ack-pre-{i}");
            let rw = old_warden.encrypt_app_data(resp.as_bytes()).unwrap();
            assert_eq!(client_decrypt(&mut client, &rw).unwrap(), resp.as_bytes());
        }
        assert_eq!(old_warden.read_seq(), 3);
        assert_eq!(old_warden.write_seq(), 3);

        // Transient snapshot -> serialize to raw bytes -> DROP old warden completely!
        let snap = old_warden.snapshot(SnapshotKind::Transient);
        let wire_row = snap.encode_full(SnapshotKind::Transient);
        drop(old_warden);

        // Restore into a brand-new warden record layer
        let decoded = SerializableTls13State::decode_full(&wire_row).unwrap();
        let mut new_warden = Tls13RecordLayer::from_state(decoded, AeadBackend::AwsLcRs).unwrap();
        assert_eq!(new_warden.read_seq(), 3);
        assert_eq!(new_warden.write_seq(), 3);

        // Continue bidirectional encrypted traffic with the SAME live rustls client!
        for i in 0..3 {
            let msg = format!("a1-post-{i}");
            let w = client_encrypt(&mut client, msg.as_bytes());
            new_warden.push_rx_ciphertext(&w);
            assert_eq!(
                new_warden.try_decrypt_next().unwrap(),
                Some(DecryptedRecord::ApplicationData(msg.into_bytes()))
            );
            let resp = format!("a1-ack-post-{i}");
            let rw = new_warden.encrypt_app_data(resp.as_bytes()).unwrap();
            assert_eq!(client_decrypt(&mut client, &rw).unwrap(), resp.as_bytes());
        }
        assert_eq!(new_warden.read_seq(), 6);
        assert_eq!(new_warden.write_seq(), 6);
    }

    // 3b: Option A2 live migration across ALL 3 cipher suites + Ed25519 & P-256 + D11.1 rollback!
    for (sb, cert_id, cert_bundle, sni, scheme, ecdhe) in [
        (
            SandboxId(301),
            CertId(1),
            &ed_cert,
            "migrate-ed.sandbox.test",
            TlsSignatureScheme::Ed25519,
            EcdheBackend::PureRustDalek,
        ),
        (
            SandboxId(302),
            CertId(2),
            &p256_cert,
            "migrate-p256.sandbox.test",
            TlsSignatureScheme::EcdsaSecp256r1Sha256,
            EcdheBackend::Ring,
        ),
    ] {
        for suite in [
            Tls13CipherSuite::Aes128GcmSha256,
            Tls13CipherSuite::Aes256GcmSha384,
            Tls13CipherSuite::ChaCha20Poly1305Sha256,
        ] {
            let aead_backend = if suite == Tls13CipherSuite::ChaCha20Poly1305Sha256 {
                // Exercise our zero-dep pure-Rust ChaCha20-Poly1305 end-to-end against real rustls!
                AeadBackend::PureRustZeroDep
            } else {
                AeadBackend::AwsLcRs
            };
            let signer: Arc<dyn RemoteSignerClient> =
                Arc::new(worker.channel_client(sb, cert_id, scheme));
            let mut srv_cfg = CustomTls13Config::new(
                vec![cert_bundle.cert_der.as_ref().to_vec()],
                signer,
                aead_backend,
                ecdhe,
            );
            srv_cfg.cipher_suites = vec![suite];

            let cli_cfg = build_rustls_client_config(
                RustlsProvider::AwsLcRs,
                cert_bundle.cert_der.clone(),
                Some(suite),
            );
            let (mut client, est) = handshake_custom_tls13_in_memory(srv_cfg, cli_cfg, sni)
                .expect("Option A2 handshake");
            assert_eq!(est.suite, suite);
            assert_eq!(est.server_name.as_deref(), Some(sni));
            let mut old_warden = est.record_layer;

            // Pre-migration exchange
            let w1 = client_encrypt(&mut client, b"pre-move-hello");
            old_warden.push_rx_ciphertext(&w1);
            assert_eq!(
                old_warden.try_decrypt_next().unwrap(),
                Some(DecryptedRecord::ApplicationData(b"pre-move-hello".to_vec()))
            );
            let r1 = old_warden.encrypt_app_data(b"pre-move-reply").unwrap();
            assert_eq!(client_decrypt(&mut client, &r1).unwrap(), b"pre-move-reply");

            // D11.1 blue-green rollback test: restore standby, abort before commit -> old warden resumes!
            let snap_abort = old_warden.snapshot(SnapshotKind::Transient);
            let compact_abort = snap_abort.encode_compact().unwrap();
            let standby_aborted = StandbyTlsConnection::restore_standby(
                SerializableTls13State::decode_compact(&compact_abort).unwrap(),
                Vec::new(),
                aead_backend,
            )
            .unwrap();
            assert!(standby_aborted.is_ready());
            // Standby crashes before commit (never sent a single TLS record!)
            drop(standby_aborted);

            // Old warden resumes over untouched state with ZERO nonce reuse!
            let r2 = old_warden
                .encrypt_app_data(b"after-aborted-upgrade")
                .unwrap();
            assert_eq!(
                client_decrypt(&mut client, &r2).unwrap(),
                b"after-aborted-upgrade"
            );
            assert_eq!(old_warden.write_seq(), 2);

            // Real committed migration/upgrade using 120-byte compact row!
            let snap_commit = old_warden.snapshot(SnapshotKind::Transient);
            let compact_commit = snap_commit.encode_compact().unwrap();
            let standby = StandbyTlsConnection::restore_standby(
                SerializableTls13State::decode_compact(&compact_commit).unwrap(),
                Vec::new(),
                aead_backend,
            )
            .unwrap();
            assert!(standby.is_ready());
            // Retire old warden BEFORE committing standby (D11.1 commit rule!)
            drop(old_warden);
            let mut new_warden = standby.commit();

            // Post-migration bidirectional communication with the SAME live rustls client
            let w2 = client_encrypt(&mut client, b"post-move-hello");
            new_warden.push_rx_ciphertext(&w2);
            assert_eq!(
                new_warden.try_decrypt_next().unwrap(),
                Some(DecryptedRecord::ApplicationData(
                    b"post-move-hello".to_vec()
                ))
            );
            let r3 = new_warden.encrypt_app_data(b"post-move-reply").unwrap();
            assert_eq!(
                client_decrypt(&mut client, &r3).unwrap(),
                b"post-move-reply"
            );
        }
    }
}

// ===========================================================================
// 4. KeyUpdate (RFC 8446 §4.6.3) BEFORE and AFTER transient migration (Option A2)
// ===========================================================================

#[test]
fn test_key_update_before_and_after_transient_migration_option_a2() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit::default());
    let cert = generate_ed25519_cert("keyupdate.sandbox.test");
    worker.register_key(SandboxId(400), CertId(1), cert.private_key.clone());

    for suite in [
        Tls13CipherSuite::Aes128GcmSha256,
        Tls13CipherSuite::Aes256GcmSha384,
        Tls13CipherSuite::ChaCha20Poly1305Sha256,
    ] {
        let signer: Arc<dyn RemoteSignerClient> =
            Arc::new(worker.channel_client(SandboxId(400), CertId(1), TlsSignatureScheme::Ed25519));
        let mut srv_cfg = CustomTls13Config::new(
            vec![cert.cert_der.as_ref().to_vec()],
            signer,
            AeadBackend::AwsLcRs,
            EcdheBackend::PureRustDalek,
        );
        srv_cfg.cipher_suites = vec![suite];
        let cli_cfg =
            build_rustls_client_config(RustlsProvider::AwsLcRs, cert.cert_der.clone(), Some(suite));

        let (mut client, est) =
            handshake_custom_tls13_in_memory(srv_cfg, cli_cfg, "keyupdate.sandbox.test").unwrap();
        let mut server = est.record_layer;
        assert!(server.has_traffic_secrets());

        // Gen 0 traffic
        let w = client_encrypt(&mut client, b"gen0-c2s");
        server.push_rx_ciphertext(&w);
        assert_eq!(
            server.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::ApplicationData(b"gen0-c2s".to_vec()))
        );
        let rw = server.encrypt_app_data(b"gen0-s2c").unwrap();
        assert_eq!(client_decrypt(&mut client, &rw).unwrap(), b"gen0-s2c");

        // --- Pre-migration Client-initiated KeyUpdate (update_requested) ---
        client.refresh_traffic_keys().unwrap();
        let mut ku_c2s = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut ku_c2s).unwrap();
        }
        server.push_rx_ciphertext(&ku_c2s);
        let resp_ku = match server.try_decrypt_next().unwrap() {
            Some(DecryptedRecord::KeyUpdatedRxAndTx { response_record }) => response_record,
            other => panic!("expected KeyUpdatedRxAndTx, got {other:?}"),
        };
        assert_eq!(server.read_seq(), 0);
        assert_eq!(server.write_seq(), 0);
        // Deliver server's KeyUpdate(update_not_requested) response to client
        assert!(client_decrypt(&mut client, &resp_ku).unwrap().is_empty());

        // Exchange under gen-1 keys
        let w = client_encrypt(&mut client, b"gen1-c2s");
        server.push_rx_ciphertext(&w);
        assert_eq!(
            server.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::ApplicationData(b"gen1-c2s".to_vec()))
        );
        let rw = server.encrypt_app_data(b"gen1-s2c").unwrap();
        assert_eq!(client_decrypt(&mut client, &rw).unwrap(), b"gen1-s2c");

        // --- Transient snapshot -> serialize compact 120-byte row -> DROP old server -> restore! ---
        let snap = server.snapshot(SnapshotKind::Transient);
        let encoded = snap.encode_compact().unwrap();
        let gen_before_move = server.key_update_generation();
        drop(server);

        let restored_state = SerializableTls13State::decode_compact(&encoded).unwrap();
        let mut restored =
            Tls13RecordLayer::from_state(restored_state, AeadBackend::AwsLcRs).unwrap();
        assert_eq!(restored.key_update_generation(), gen_before_move);
        assert!(restored.has_traffic_secrets());

        // Traffic immediately after migration (still gen-1)
        let w = client_encrypt(&mut client, b"post-move-gen1-c2s");
        restored.push_rx_ciphertext(&w);
        assert_eq!(
            restored.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::ApplicationData(
                b"post-move-gen1-c2s".to_vec()
            ))
        );
        let rw = restored.encrypt_app_data(b"post-move-gen1-s2c").unwrap();
        assert_eq!(
            client_decrypt(&mut client, &rw).unwrap(),
            b"post-move-gen1-s2c"
        );

        // --- Post-migration Server-initiated KeyUpdate (update_requested) ---
        let srv_ku = restored
            .initiate_key_update(KeyUpdateRequest::UpdateRequested)
            .unwrap();
        assert_eq!(restored.write_seq(), 0);
        assert!(client_decrypt(&mut client, &srv_ku).unwrap().is_empty());

        // Per rustls's DoS-hardening (RFC 8446 §4.6.3), rustls defers sending its
        // KeyUpdate(update_not_requested) reply until its next application write,
        // emitting [KeyUpdate(update_not_requested)][AppData(gen2)] together.
        let w = client_encrypt(&mut client, b"post-move-gen2-c2s");
        restored.push_rx_ciphertext(&w);
        assert_eq!(
            restored.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::KeyUpdatedRxOnly)
        );
        assert_eq!(restored.read_seq(), 0);
        assert_eq!(
            restored.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::ApplicationData(
                b"post-move-gen2-c2s".to_vec()
            ))
        );
        assert_eq!(restored.read_seq(), 1);
        let rw = restored.encrypt_app_data(b"post-move-gen2-s2c").unwrap();
        assert_eq!(
            client_decrypt(&mut client, &rw).unwrap(),
            b"post-move-gen2-s2c"
        );

        // --- Post-migration Client-initiated KeyUpdate again! ---
        client.refresh_traffic_keys().unwrap();
        let mut ku2 = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut ku2).unwrap();
        }
        restored.push_rx_ciphertext(&ku2);
        let resp_ku2 = match restored.try_decrypt_next().unwrap() {
            Some(DecryptedRecord::KeyUpdatedRxAndTx { response_record }) => response_record,
            other => panic!("expected KeyUpdatedRxAndTx, got {other:?}"),
        };
        assert!(client_decrypt(&mut client, &resp_ku2).unwrap().is_empty());

        let w = client_encrypt(&mut client, b"post-move-gen3-c2s");
        restored.push_rx_ciphertext(&w);
        assert_eq!(
            restored.try_decrypt_next().unwrap(),
            Some(DecryptedRecord::ApplicationData(
                b"post-move-gen3-c2s".to_vec()
            ))
        );
        let rw = restored.encrypt_app_data(b"post-move-gen3-s2c").unwrap();
        assert_eq!(
            client_decrypt(&mut client, &rw).unwrap(),
            b"post-move-gen3-s2c"
        );
    }
}

// ===========================================================================
// 5. Durable snapshot safety: strip/zero secrets & prevent dual-resume reuse
// ===========================================================================

#[test]
fn test_durable_snapshot_strips_zeroes_secrets_and_blocks_dual_resume_reuse() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit::default());
    let cert = generate_ed25519_cert("durable.sandbox.test");
    worker.register_key(SandboxId(500), CertId(1), cert.private_key.clone());

    let signer: Arc<dyn RemoteSignerClient> =
        Arc::new(worker.channel_client(SandboxId(500), CertId(1), TlsSignatureScheme::Ed25519));
    let srv_cfg = CustomTls13Config::new(
        vec![cert.cert_der.as_ref().to_vec()],
        signer,
        AeadBackend::AwsLcRs,
        EcdheBackend::PureRustDalek,
    );
    let cli_cfg = build_rustls_client_config(
        RustlsProvider::AwsLcRs,
        cert.cert_der.clone(),
        Some(Tls13CipherSuite::Aes128GcmSha256),
    );
    let (_client, est) =
        handshake_custom_tls13_in_memory(srv_cfg, cli_cfg, "durable.sandbox.test").unwrap();
    let live_layer = est.record_layer;

    // Capture live secret slices from transient snapshot to verify zero leakage in durable bytes.
    let transient = live_layer.snapshot(SnapshotKind::Transient);
    assert_eq!(transient.status, TlsConnStatus::Active as u8);
    assert!(
        transient.client_app_traffic_secret[..32]
            .iter()
            .any(|&b| b != 0)
    );
    assert!(
        transient.server_app_traffic_secret[..32]
            .iter()
            .any(|&b| b != 0)
    );

    // Take DURABLE snapshot and serialize both compact and full rows.
    let durable = live_layer.snapshot(SnapshotKind::Durable);
    assert_eq!(durable.status, TlsConnStatus::Reset as u8);
    assert!(!durable.has_traffic_secrets);
    assert_eq!(durable.client_app_traffic_secret, [0u8; 48]);
    assert_eq!(durable.server_app_traffic_secret, [0u8; 48]);
    assert_eq!(durable.rx_key, [0u8; 32]);
    assert_eq!(durable.rx_iv, [0u8; 12]);
    assert_eq!(durable.tx_key, [0u8; 32]);
    assert_eq!(durable.tx_iv, [0u8; 12]);

    let durable_full_bytes = live_layer
        .snapshot(SnapshotKind::Transient)
        .encode_full(SnapshotKind::Durable);
    let durable_compact_bytes = durable.encode_compact().unwrap();

    // Assert NO 8-byte window of any live secret appears anywhere in serialized durable bytes!
    for secret_slice in [
        &transient.client_app_traffic_secret[..32],
        &transient.server_app_traffic_secret[..32],
        &transient.rx_key[..16],
        &transient.tx_key[..16],
    ] {
        for needle in secret_slice.windows(8) {
            assert!(
                !durable_full_bytes.windows(8).any(|w| w == needle),
                "durable full snapshot leaked secret bytes!"
            );
            assert!(
                !durable_compact_bytes.windows(8).any(|w| w == needle),
                "durable compact snapshot leaked secret bytes!"
            );
        }
    }

    // Resume the SAME durable snapshot TWICE into two independent clones -> BOTH must refuse I/O!
    let mut clone1 = Tls13RecordLayer::from_state(
        SerializableTls13State::decode_full(&durable_full_bytes).unwrap(),
        AeadBackend::AwsLcRs,
    )
    .unwrap();
    let mut clone2 = Tls13RecordLayer::from_state(
        SerializableTls13State::decode_compact(&durable_compact_bytes).unwrap(),
        AeadBackend::AwsLcRs,
    )
    .unwrap();

    assert_eq!(clone1.status(), TlsConnStatus::Reset);
    assert_eq!(clone2.status(), TlsConnStatus::Reset);
    assert_eq!(
        clone1.encrypt_app_data(b"clone1-secret-msg"),
        Err(RecordLayerError::ConnectionReset)
    );
    assert_eq!(
        clone2.encrypt_app_data(b"clone2-secret-msg"),
        Err(RecordLayerError::ConnectionReset)
    );
    assert_eq!(
        clone1.try_decrypt_next(),
        Err(RecordLayerError::ConnectionReset)
    );
    assert_eq!(
        clone2.try_decrypt_next(),
        Err(RecordLayerError::ConnectionReset)
    );
}

// ===========================================================================
// 6. Mid-handshake freeze bound (50 ms): fast finishes vs stalled cleanly resets
// ===========================================================================

#[test]
fn test_mid_handshake_freeze_bound_fast_and_stalled() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit::default());
    let cert = generate_ed25519_cert("freeze.sandbox.test");
    worker.register_key(SandboxId(600), CertId(1), cert.private_key.clone());

    let signer: Arc<dyn RemoteSignerClient> =
        Arc::new(worker.channel_client(SandboxId(600), CertId(1), TlsSignatureScheme::Ed25519));
    let srv_cfg = CustomTls13Config::new(
        vec![cert.cert_der.as_ref().to_vec()],
        signer,
        AeadBackend::AwsLcRs,
        EcdheBackend::PureRustDalek,
    );
    let cli_cfg = build_rustls_client_config(
        RustlsProvider::AwsLcRs,
        cert.cert_der.clone(),
        Some(Tls13CipherSuite::Aes128GcmSha256),
    );

    // --- Case A: client finishes within the 50 ms bound -> preserved in transient snapshot! ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cli_cfg_c = Arc::clone(&cli_cfg);

        let cli_thread = thread::spawn(move || {
            let mut tcp = TcpStream::connect(addr).unwrap();
            let mut client = ClientConnection::new(
                cli_cfg_c,
                ServerName::try_from("freeze.sandbox.test".to_owned()).unwrap(),
            )
            .unwrap();
            // Send ClientHello
            let mut buf = Vec::new();
            client.write_tls(&mut buf).unwrap();
            tcp.write_all(&buf).unwrap();

            // Read ServerHello..Finished
            let mut tmp = [0u8; 4096];
            while client.is_handshaking() {
                let n = tcp.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                client.read_tls(&mut &tmp[..n]).unwrap();
                client.process_new_packets().unwrap();
                if client.wants_write() {
                    // Brief 10ms network jitter, still well inside 50ms freeze bound!
                    thread::sleep(Duration::from_millis(10));
                    let mut out = Vec::new();
                    while client.wants_write() {
                        client.write_tls(&mut out).unwrap();
                    }
                    tcp.write_all(&out).unwrap();
                }
            }
            // Send encrypted app data after server migrates!
            let wire = client_encrypt(&mut client, b"survived-mid-hs-freeze");
            tcp.write_all(&wire).unwrap();
            let n = tcp.read(&mut tmp).unwrap();
            let reply = client_decrypt(&mut client, &tmp[..n]).unwrap();
            assert_eq!(reply, b"ack-survived");
        });

        let (mut srv_tcp, _) = listener.accept().unwrap();
        let mut hs = CustomTls13ServerHandshake::new(srv_cfg.clone());
        let mut tmp = [0u8; 2048];
        // Read ClientHello and transmit ServerHello..Finished (now mid-handshake!)
        let n = srv_tcp.read(&mut tmp).unwrap();
        hs.feed_rx(&tmp[..n]);
        assert!(hs.poll().unwrap().is_none());
        let tx = hs.take_tx();
        srv_tcp.write_all(&tx).unwrap();

        // Trigger freeze with 50 ms bound!
        let outcome = freeze_mid_handshake_with_bound(
            &mut hs,
            &mut srv_tcp,
            Duration::from_millis(50),
            SnapshotKind::Transient,
        );
        let (state, leftover) = match outcome {
            FreezeHandshakeOutcome::CompletedAndSnapshotted {
                state,
                leftover_ciphertext,
                elapsed,
            } => {
                assert!(
                    elapsed < Duration::from_millis(50),
                    "fast client should finish inside 50ms bound (took {elapsed:?})"
                );
                (state, leftover_ciphertext)
            }
            other => panic!("expected CompletedAndSnapshotted, got {other:?}"),
        };

        let mut restored = Tls13RecordLayer::from_state(state, AeadBackend::AwsLcRs).unwrap();
        if !leftover.is_empty() {
            restored.push_rx_ciphertext(&leftover);
        }
        let plain = tcp_read_decrypted_app_data(&mut restored, &mut srv_tcp)
            .unwrap()
            .unwrap();
        assert_eq!(plain, b"survived-mid-hs-freeze");
        let reply = restored.encrypt_app_data(b"ack-survived").unwrap();
        srv_tcp.write_all(&reply).unwrap();

        cli_thread.join().unwrap();
    }

    // --- Case B: stalled client never sends Finished -> cleanly reset at ~50 ms bound! ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cli_cfg_c = Arc::clone(&cli_cfg);

        let cli_thread = thread::spawn(move || {
            let mut tcp = TcpStream::connect(addr).unwrap();
            let mut client = ClientConnection::new(
                cli_cfg_c,
                ServerName::try_from("freeze.sandbox.test".to_owned()).unwrap(),
            )
            .unwrap();
            let mut buf = Vec::new();
            client.write_tls(&mut buf).unwrap();
            tcp.write_all(&buf).unwrap();
            // Intentionally stall past the 50 ms freeze bound without sending Finished!
            thread::sleep(Duration::from_millis(120));
        });

        let (mut srv_tcp, _) = listener.accept().unwrap();
        let mut hs = CustomTls13ServerHandshake::new(srv_cfg);
        let mut tmp = [0u8; 2048];
        let n = srv_tcp.read(&mut tmp).unwrap();
        hs.feed_rx(&tmp[..n]);
        assert!(hs.poll().unwrap().is_none());
        let tx = hs.take_tx();
        srv_tcp.write_all(&tx).unwrap();

        let outcome = freeze_mid_handshake_with_bound(
            &mut hs,
            &mut srv_tcp,
            Duration::from_millis(50),
            SnapshotKind::Transient,
        );
        match outcome {
            FreezeHandshakeOutcome::TimedOutAndReset { state, elapsed } => {
                assert!(
                    elapsed >= Duration::from_millis(45) && elapsed < Duration::from_millis(150),
                    "freeze bound should trigger right around 50 ms (got {elapsed:?})"
                );
                assert_eq!(state.status, TlsConnStatus::Reset as u8);
                assert_eq!(state.client_app_traffic_secret, [0u8; 48]);
                assert_eq!(state.server_app_traffic_secret, [0u8; 48]);
            }
            other => panic!("expected TimedOutAndReset, got {other:?}"),
        }

        cli_thread.join().unwrap();
    }
}

// ===========================================================================
// 7. Worker remote signer isolation, domain separation & rate limiting (B:F4.3)
// ===========================================================================

#[test]
fn test_worker_remote_signer_isolation_and_per_sandbox_rate_limiting_f4_3() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit {
        burst: 5,
        per_second: 10.0,
        max_queue_depth: 64,
    });

    let cert_a = generate_ed25519_cert("a.sandbox.test");
    let cert_b = generate_ed25519_cert("b.sandbox.test");
    let sb_a = SandboxId(701);
    let sb_b = SandboxId(702);
    worker.register_key(sb_a, CertId(1), cert_a.private_key.clone());
    worker.register_key(sb_b, CertId(2), cert_b.private_key.clone());

    // 7a: Domain-separation check — worker MUST refuse arbitrary payloads!
    assert_eq!(
        worker.sign_for_sandbox(
            sb_a,
            CertId(1),
            TlsSignatureScheme::Ed25519,
            b"compromised-warden-arbitrary-message"
        ),
        Err(RemoteSignError::InvalidSigningContext)
    );
    assert_eq!(worker.rejected_context_count(), 1);

    // 7b: Cross-sandbox isolation — sandbox A CANNOT sign with sandbox B's CertId!
    let mut valid_verify_msg = TLS13_SERVER_VERIFY_PREFIX.to_vec();
    valid_verify_msg.extend_from_slice(&[0xAB; 32]);
    assert_eq!(
        worker.sign_for_sandbox(
            sb_a,
            CertId(2),
            TlsSignatureScheme::Ed25519,
            &valid_verify_msg
        ),
        Err(RemoteSignError::UnknownCert)
    );

    // 7c: Flood isolation (Hazard B:F4.3)
    // Add slight signing delay (1 ms) so any queue starvation would be immediately visible.
    worker.set_artificial_sign_delay(Duration::from_millis(1));

    let worker_flood = Arc::clone(&worker);
    let msg_flood = valid_verify_msg.clone();
    let flood_handle = thread::spawn(move || {
        let mut ok = 0u32;
        let mut throttled = 0u32;
        for _ in 0..100 {
            match worker_flood.sign_for_sandbox(
                sb_a,
                CertId(1),
                TlsSignatureScheme::Ed25519,
                &msg_flood,
            ) {
                Ok(_) => ok += 1,
                Err(RemoteSignError::RateLimited) => throttled += 1,
                Err(other) => panic!("unexpected flood error: {other:?}"),
            }
        }
        (ok, throttled)
    });

    // Lease renewal loop runs concurrently with flood — MUST stay completely unblocked!
    let worker_lease = Arc::clone(&worker);
    let lease_handle = thread::spawn(move || {
        let mut max_renewal = Duration::ZERO;
        for _ in 0..50 {
            let t0 = Instant::now();
            let _ = worker_lease.renew_lease();
            let dt = t0.elapsed();
            if dt > max_renewal {
                max_renewal = dt;
            }
            thread::sleep(Duration::from_millis(1));
        }
        max_renewal
    });

    // Legitimate Sandbox B completes 5 real signing operations smoothly during Sandbox A's flood!
    let t_b0 = Instant::now();
    for _ in 0..5 {
        let sig = worker
            .sign_for_sandbox(
                sb_b,
                CertId(2),
                TlsSignatureScheme::Ed25519,
                &valid_verify_msg,
            )
            .expect("sandbox B must NOT be throttled by sandbox A flood");
        assert_eq!(sig.len(), 64);
    }
    let b_elapsed = t_b0.elapsed();

    let (a_ok, a_throttled) = flood_handle.join().unwrap();
    let max_lease_dt = lease_handle.join().unwrap();

    // Sandbox A consumed 2 tokens in 7a/7b before flood, leaving ~3 burst tokens + tiny refill.
    assert!(
        a_throttled >= 90,
        "sandbox A flood must be rate-limited (ok={a_ok}, throttled={a_throttled})"
    );
    assert!(
        b_elapsed < Duration::from_millis(100),
        "sandbox B should not be stalled by sandbox A flood (elapsed={b_elapsed:?})"
    );
    assert!(
        max_lease_dt < Duration::from_millis(5),
        "worker lease renewals must never stall behind signing queue (max={max_lease_dt:?})"
    );
}

// ===========================================================================
// 8. Per-port PortTlsPolicy::{Terminate, Passthrough} + PROXY v2 preamble
// ===========================================================================

#[test]
fn test_per_port_tls_policy_terminate_and_passthrough_with_proxy_v2() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit::default());
    let warden_cert = generate_ed25519_cert("terminate.sandbox.test");
    let guest_cert = generate_ecdsa_p256_cert("passthrough.sandbox.test");
    worker.register_key(SandboxId(800), CertId(1), warden_cert.private_key.clone());

    let signer: Arc<dyn RemoteSignerClient> =
        Arc::new(worker.channel_client(SandboxId(800), CertId(1), TlsSignatureScheme::Ed25519));
    let tls_cfg = CustomTls13Config::new(
        vec![warden_cert.cert_der.as_ref().to_vec()],
        signer,
        AeadBackend::AwsLcRs,
        EcdheBackend::PureRustDalek,
    );

    let mut router = WardenIngressRouter::new(tls_cfg);
    router.set_policy(443, PortTlsPolicy::Terminate { guest_port: 8080 });
    router.set_policy(8443, PortTlsPolicy::Passthrough { guest_port: 8443 });
    let router = Arc::new(router);

    // --- 8a: PortTlsPolicy::Terminate { guest_port: 8080 } with IPv4 PROXY v2 + TLVs ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen_addr = listener.local_addr().unwrap();
        let real_client_ip: SocketAddr = "203.0.113.77:51234".parse().unwrap();
        let edge_dst_ip: SocketAddr = "198.51.100.10:443".parse().unwrap();
        let cli_cfg = build_rustls_client_config(
            RustlsProvider::AwsLcRs,
            warden_cert.cert_der.clone(),
            Some(Tls13CipherSuite::Aes128GcmSha256),
        );

        let edge_client = thread::spawn(move || {
            let mut tcp = TcpStream::connect(listen_addr).unwrap();
            // Edge prepends PROXY v2 preamble with an ALPN TLV, then relays TLS bytes.
            let tlv = [0x01, 0x00, 0x02, b'h', b'2'];
            let preamble = encode_proxy_v2(real_client_ip, edge_dst_ip, &tlv);
            tcp.write_all(&preamble).unwrap();

            let mut client = ClientConnection::new(
                cli_cfg,
                ServerName::try_from("terminate.sandbox.test".to_owned()).unwrap(),
            )
            .unwrap();
            let mut stream = rustls::Stream::new(&mut client, &mut tcp);
            stream.write_all(b"GET /hello HTTP/1.1\r\n\r\n").unwrap();
            stream.flush().unwrap();
            let mut resp = [0u8; 64];
            let n = stream.read(&mut resp).unwrap();
            assert_eq!(&resp[..n], b"HTTP/1.1 200 OK\r\n\r\n");
        });

        let (mut srv_tcp, peer) = listener.accept().unwrap();
        let accepted = router.accept_over_tcp(443, &mut srv_tcp, peer).unwrap();
        assert_eq!(accepted.client_peer_addr, real_client_ip);
        assert_eq!(accepted.guest_port, 8080);

        match accepted.mode {
            IngressMode::Terminated {
                mut record_layer,
                server_name,
            } => {
                assert_eq!(server_name.as_deref(), Some("terminate.sandbox.test"));
                let plain = tcp_read_decrypted_app_data(&mut record_layer, &mut srv_tcp)
                    .unwrap()
                    .unwrap();
                assert_eq!(plain, b"GET /hello HTTP/1.1\r\n\r\n");
                let enc = record_layer
                    .encrypt_app_data(b"HTTP/1.1 200 OK\r\n\r\n")
                    .unwrap();
                srv_tcp.write_all(&enc).unwrap();
            }
            IngressMode::Passthrough { .. } => panic!("expected Terminated mode"),
        }
        assert_eq!(worker.signed_count(), 1);
        edge_client.join().unwrap();
    }

    // --- 8b: PortTlsPolicy::Passthrough { guest_port: 8443 } with IPv6 PROXY v2 ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen_addr = listener.local_addr().unwrap();
        let real_client_v6: SocketAddr = "[2001:db8::cafe]:60000".parse().unwrap();
        let edge_dst_v6: SocketAddr = "[2001:db8::1]:8443".parse().unwrap();
        let cli_cfg = build_rustls_client_config(
            RustlsProvider::AwsLcRs,
            guest_cert.cert_der.clone(),
            Some(Tls13CipherSuite::Aes128GcmSha256),
        );

        let edge_client = thread::spawn(move || {
            let mut tcp = TcpStream::connect(listen_addr).unwrap();
            let preamble = encode_proxy_v2(real_client_v6, edge_dst_v6, &[]);
            tcp.write_all(&preamble).unwrap();

            let mut client = ClientConnection::new(
                cli_cfg,
                ServerName::try_from("passthrough.sandbox.test".to_owned()).unwrap(),
            )
            .unwrap();
            let mut stream = rustls::Stream::new(&mut client, &mut tcp);
            stream.write_all(b"e2e-guest-secret").unwrap();
            stream.flush().unwrap();
            let mut resp = [0u8; 64];
            let n = stream.read(&mut resp).unwrap();
            assert_eq!(&resp[..n], b"guest-terminated-ok");
        });

        let (mut srv_tcp, peer) = listener.accept().unwrap();
        let accepted = router.accept_over_tcp(8443, &mut srv_tcp, peer).unwrap();
        assert_eq!(accepted.client_peer_addr, real_client_v6);
        assert_eq!(accepted.guest_port, 8443);

        // Guest runs its OWN TLS server directly on the stripped ciphertext stream!
        match accepted.mode {
            IngressMode::Passthrough { initial_ciphertext } => {
                // Build a guest-side TLS 1.3 server with guest's own private key (warden never touches it!)
                let guest_worker = WorkerRemoteSigner::new(PerSandboxRateLimit::default());
                guest_worker.register_key(
                    SandboxId(999),
                    CertId(99),
                    guest_cert.private_key.clone(),
                );
                let guest_signer: Arc<dyn RemoteSignerClient> =
                    Arc::new(guest_worker.channel_client(
                        SandboxId(999),
                        CertId(99),
                        TlsSignatureScheme::EcdsaSecp256r1Sha256,
                    ));
                let guest_tls_cfg = build_rustls_server_config(
                    RustlsProvider::AwsLcRs,
                    vec![guest_cert.cert_der.clone()],
                    guest_signer,
                    None,
                );
                let mut guest_srv = ServerConnection::new(guest_tls_cfg).unwrap();
                if !initial_ciphertext.is_empty() {
                    let mut slice = initial_ciphertext.as_slice();
                    while !slice.is_empty() {
                        guest_srv.read_tls(&mut slice).unwrap();
                    }
                    guest_srv.process_new_packets().unwrap();
                }
                let mut guest_stream = rustls::Stream::new(&mut guest_srv, &mut srv_tcp);
                let mut buf = [0u8; 64];
                let n = guest_stream.read(&mut buf).unwrap();
                assert_eq!(&buf[..n], b"e2e-guest-secret");
                guest_stream.write_all(b"guest-terminated-ok").unwrap();
                guest_stream.flush().unwrap();
            }
            IngressMode::Terminated { .. } => panic!("expected Passthrough mode"),
        }
        // Worker signer was NOT invoked for passthrough!
        assert_eq!(worker.signed_count(), 1);
        edge_client.join().unwrap();
    }
}

// ===========================================================================
// 9. Host OpenSSL 3.x (`openssl s_client`) real interoperability test!
//    Tests handshake, live transient migration, AND post-migration KeyUpdate!
// ===========================================================================

#[test]
fn test_openssl_s_client_interop_live_migration_and_key_update() {
    // Check if host `openssl` is installed (it is OpenSSL 3.0.13 on this machine).
    let version_out = Command::new("openssl").arg("version").output();
    let Ok(vout) = version_out else {
        eprintln!("SKIPPING openssl interop: `openssl` binary not found");
        return;
    };
    assert!(vout.status.success());

    let tmp_dir = TempDirGuard::new("rvisor-t9-openssl");
    let cert = generate_ecdsa_p256_cert("localhost");
    let cert_path = tmp_dir.path.join("ca.pem");
    std::fs::write(&cert_path, &cert.cert_pem).expect("write test CA PEM");

    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit::default());
    worker.register_key(SandboxId(900), CertId(1), cert.private_key.clone());

    // --- 9a: OpenSSL s_client <-> Option A2 (Custom TLS 1.3 + remote P-256 signer + migration + KeyUpdate!) ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let signer: Arc<dyn RemoteSignerClient> = Arc::new(worker.channel_client(
            SandboxId(900),
            CertId(1),
            TlsSignatureScheme::EcdsaSecp256r1Sha256,
        ));
        let srv_cfg = CustomTls13Config::new(
            vec![cert.cert_der.as_ref().to_vec()],
            signer,
            AeadBackend::AwsLcRs,
            EcdheBackend::PureRustDalek,
        );

        let srv_thread = thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut hs = CustomTls13ServerHandshake::new(srv_cfg);
            let mut tmp = [0u8; 4096];

            // Complete handshake with real OpenSSL 3.0.13 s_client
            let est = loop {
                if let Some(est) = hs.poll().expect("Option A2 poll against openssl") {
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
                assert!(n > 0, "unexpected EOF from openssl during handshake");
                hs.feed_rx(&tmp[..n]);
            };
            let mut old_warden = est.record_layer;

            // Pre-migration encrypted exchange
            let m1 = tcp_read_decrypted_app_data(&mut old_warden, &mut tcp)
                .unwrap()
                .unwrap();
            assert_eq!(m1, b"hello-openssl-pre-move\n");
            let r1 = old_warden
                .encrypt_app_data(b"ack-openssl-pre-move\n")
                .unwrap();
            tcp.write_all(&r1).unwrap();
            tcp.flush().unwrap();

            // LIVE MIGRATION: transient snapshot -> 120-byte binary row -> DROP old warden -> restore!
            let snap = old_warden.snapshot(SnapshotKind::Transient);
            let encoded = snap.encode_compact().unwrap();
            let leftover = old_warden.take_buffered_rx_ciphertext();
            drop(old_warden);

            let mut new_warden = Tls13RecordLayer::from_state(
                SerializableTls13State::decode_compact(&encoded).unwrap(),
                AeadBackend::AwsLcRs,
            )
            .unwrap();
            if !leftover.is_empty() {
                new_warden.push_rx_ciphertext(&leftover);
            }

            // Post-migration server-initiated KeyUpdate(UpdateRequested) against real OpenSSL 3.0.13!
            let ku = new_warden
                .initiate_key_update(KeyUpdateRequest::UpdateRequested)
                .unwrap();
            tcp.write_all(&ku).unwrap();
            tcp.flush().unwrap();

            // Immediately send app data encrypted under the NEW server generation-1 key!
            let r2 = new_warden
                .encrypt_app_data(b"ack-openssl-post-move-gen1\n")
                .unwrap();
            tcp.write_all(&r2).unwrap();
            tcp.flush().unwrap();

            // OpenSSL processes KeyUpdate(UpdateRequested), sends back KeyUpdate(UpdateNotRequested),
            // and then encrypts the next client message under OpenSSL's NEW generation-1 key!
            let m2 = tcp_read_decrypted_app_data(&mut new_warden, &mut tcp)
                .unwrap()
                .unwrap();
            assert_eq!(m2, b"hello-openssl-post-move-gen1\n");
            assert!(
                new_warden.key_update_generation() >= 2,
                "both TX and RX must have ratcheted with OpenSSL 3.x"
            );

            let close = new_warden.encrypt_close_notify().unwrap();
            let _ = tcp.write_all(&close);
        });

        let mut child = ChildGuard::new(
            Command::new("openssl")
                .args([
                    "s_client",
                    "-connect",
                    &addr.to_string(),
                    "-tls1_3",
                    "-servername",
                    "localhost",
                    "-CAfile",
                    cert_path.to_str().unwrap(),
                    "-verify_return_error",
                    "-quiet",
                    "-ign_eof",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn openssl s_client"),
        );

        let mut stdin = child.child.stdin.take().unwrap();
        let stdout = child.child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);

        stdin.write_all(b"hello-openssl-pre-move\n").unwrap();
        stdin.flush().unwrap();

        let mut line1 = String::new();
        reader.read_line(&mut line1).unwrap();
        assert_eq!(line1, "ack-openssl-pre-move\n");

        let mut line2 = String::new();
        reader.read_line(&mut line2).unwrap();
        assert_eq!(line2, "ack-openssl-post-move-gen1\n");

        stdin.write_all(b"hello-openssl-post-move-gen1\n").unwrap();
        stdin.flush().unwrap();
        drop(stdin);

        srv_thread.join().unwrap();
    }

    // --- 9b: OpenSSL s_client <-> Option A1 (rustls + remote P-256 signer + secret extraction + migration) ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let signer: Arc<dyn RemoteSignerClient> = Arc::new(worker.channel_client(
            SandboxId(900),
            CertId(1),
            TlsSignatureScheme::EcdsaSecp256r1Sha256,
        ));
        let srv_cfg = build_rustls_server_config(
            RustlsProvider::AwsLcRs,
            vec![cert.cert_der.clone()],
            signer,
            None,
        );

        let srv_thread = thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut server = UnbufferedServerConnection::new(srv_cfg).unwrap();
            let mut incoming = Vec::new();
            let mut outgoing = Vec::new();
            let mut early = Vec::new();
            let mut tmp = [0u8; 4096];

            loop {
                let done = drive_unbuffered_rustls_to_record_layer(
                    &mut server,
                    &mut incoming,
                    &mut outgoing,
                    &mut early,
                )
                .expect("rustls unbuffered drive against openssl");
                if !outgoing.is_empty() {
                    tcp.write_all(&outgoing).unwrap();
                    tcp.flush().unwrap();
                    outgoing.clear();
                }
                if done {
                    break;
                }
                let n = tcp.read(&mut tmp).unwrap();
                assert!(n > 0);
                incoming.extend_from_slice(&tmp[..n]);
            }

            let out =
                extract_unbuffered_rustls(server, early, incoming, AeadBackend::AwsLcRs).unwrap();
            let mut layer = out.record_layer;

            // Live migration right after extraction!
            let row = layer
                .snapshot(SnapshotKind::Transient)
                .encode_full(SnapshotKind::Transient);
            let leftover = layer.take_buffered_rx_ciphertext();
            drop(layer);

            let mut migrated = Tls13RecordLayer::from_state(
                SerializableTls13State::decode_full(&row).unwrap(),
                AeadBackend::AwsLcRs,
            )
            .unwrap();
            if !leftover.is_empty() {
                migrated.push_rx_ciphertext(&leftover);
            }

            let mut received = out.early_plaintext;
            if received.is_empty() {
                received = tcp_read_decrypted_app_data(&mut migrated, &mut tcp)
                    .unwrap()
                    .unwrap();
            }
            assert_eq!(received, b"hello-a1-openssl\n");
            let reply = migrated.encrypt_app_data(b"ack-a1-openssl\n").unwrap();
            tcp.write_all(&reply).unwrap();
            tcp.flush().unwrap();
            let close = migrated.encrypt_close_notify().unwrap();
            let _ = tcp.write_all(&close);
        });

        let mut child = ChildGuard::new(
            Command::new("openssl")
                .args([
                    "s_client",
                    "-connect",
                    &addr.to_string(),
                    "-tls1_3",
                    "-servername",
                    "localhost",
                    "-CAfile",
                    cert_path.to_str().unwrap(),
                    "-verify_return_error",
                    "-quiet",
                    "-ign_eof",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn openssl s_client for A1"),
        );

        let mut stdin = child.child.stdin.take().unwrap();
        let stdout = child.child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);

        stdin.write_all(b"hello-a1-openssl\n").unwrap();
        stdin.flush().unwrap();

        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "ack-a1-openssl\n");
        drop(stdin);

        srv_thread.join().unwrap();
    }
}

// ===========================================================================
// 10. Option A2 pipelined [Finished][KeyUpdate][AppData1][partial AppData2]
//     AND HelloRetryRequest (HRR) interop against real rustls::ClientConnection
// ===========================================================================

#[test]
fn test_a2_pipelined_finished_keyupdate_and_partial_record_preservation() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit::default());
    let cert = generate_ed25519_cert("pipeline.sandbox.test");
    worker.register_key(SandboxId(1000), CertId(1), cert.private_key.clone());

    let signer: Arc<dyn RemoteSignerClient> =
        Arc::new(worker.channel_client(SandboxId(1000), CertId(1), TlsSignatureScheme::Ed25519));
    let srv_cfg = CustomTls13Config::new(
        vec![cert.cert_der.as_ref().to_vec()],
        signer,
        AeadBackend::AwsLcRs,
        EcdheBackend::PureRustDalek,
    );
    let cli_cfg = build_rustls_client_config(
        RustlsProvider::AwsLcRs,
        cert.cert_der.clone(),
        Some(Tls13CipherSuite::Aes128GcmSha256),
    );

    let mut client = ClientConnection::new(
        cli_cfg,
        ServerName::try_from("pipeline.sandbox.test".to_owned()).unwrap(),
    )
    .unwrap();
    let mut server = CustomTls13ServerHandshake::new(srv_cfg);

    // Flight 1
    let mut c2s = Vec::new();
    client.write_tls(&mut c2s).unwrap();
    server.feed_rx(&c2s);
    assert!(server.poll().unwrap().is_none());
    let s2c = server.take_tx();
    client.read_tls(&mut s2c.as_slice()).unwrap();
    client.process_new_packets().unwrap();

    // Flight 2: client pipelines [Finished][KeyUpdate(update_requested)][AppData1][partial AppData2]!
    let mut burst = Vec::new();
    while client.wants_write() {
        client.write_tls(&mut burst).unwrap();
    }
    client.refresh_traffic_keys().unwrap();
    while client.wants_write() {
        client.write_tls(&mut burst).unwrap();
    }
    let app1 = client_encrypt(&mut client, b"pipelined-gen1-msg1");
    let app2 = client_encrypt(&mut client, b"pipelined-gen1-msg2-split");
    burst.extend_from_slice(&app1);
    burst.extend_from_slice(&app2[..9]);

    // Option A2 stops cleanly right after Client Finished and preserves ALL trailing bytes!
    server.feed_rx(&burst);
    let mut layer = server
        .poll()
        .unwrap()
        .expect("handshake completes on Finished")
        .record_layer;
    assert_eq!(layer.read_seq(), 0);
    assert_eq!(layer.write_seq(), 0);

    // Record 1 in leftover buffer is the pipelined KeyUpdate(update_requested)!
    let ku_resp = match layer.try_decrypt_next().unwrap() {
        Some(DecryptedRecord::KeyUpdatedRxAndTx { response_record }) => response_record,
        other => panic!("expected pipelined KeyUpdatedRxAndTx, got {other:?}"),
    };
    assert!(client_decrypt(&mut client, &ku_resp).unwrap().is_empty());

    // Record 2 in leftover buffer is AppData1 encrypted under gen-1 key!
    assert_eq!(
        layer.try_decrypt_next().unwrap(),
        Some(DecryptedRecord::ApplicationData(
            b"pipelined-gen1-msg1".to_vec()
        ))
    );

    // Record 3 is still partial (9 bytes) -> returns Ok(None) cleanly!
    assert_eq!(layer.try_decrypt_next().unwrap(), None);

    // Migrate mid-partial-record! Carry leftover 9 bytes in transient transfer!
    let snap = layer.snapshot(SnapshotKind::Transient);
    let leftover = layer.take_buffered_rx_ciphertext();
    assert_eq!(leftover, app2[..9]);
    drop(layer);

    let mut restored = Tls13RecordLayer::from_state(snap, AeadBackend::AwsLcRs).unwrap();
    restored.push_rx_ciphertext(&leftover);
    restored.push_rx_ciphertext(&app2[9..]);
    assert_eq!(
        restored.try_decrypt_next().unwrap(),
        Some(DecryptedRecord::ApplicationData(
            b"pipelined-gen1-msg2-split".to_vec()
        ))
    );
}

#[test]
fn test_a2_hello_retry_request_interop_with_rustls_client() {
    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit::default());
    let cert = generate_ed25519_cert("hrr.sandbox.test");
    worker.register_key(SandboxId(1001), CertId(1), cert.private_key.clone());

    let signer: Arc<dyn RemoteSignerClient> =
        Arc::new(worker.channel_client(SandboxId(1001), CertId(1), TlsSignatureScheme::Ed25519));
    let srv_cfg = CustomTls13Config::new(
        vec![cert.cert_der.as_ref().to_vec()],
        signer,
        AeadBackend::AwsLcRs,
        EcdheBackend::PureRustDalek,
    );

    // Configure rustls client with SECP256R1 FIRST and X25519 SECOND so its ClientHello1
    // sends ONLY a SECP256R1 key_share, forcing Option A2 to emit an RFC 8446 HelloRetryRequest!
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert_der.clone()).unwrap();
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![
        rustls::crypto::aws_lc_rs::kx_group::SECP256R1,
        rustls::crypto::aws_lc_rs::kx_group::X25519,
    ];
    let cli_cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );

    let (mut client, mut est) =
        handshake_custom_tls13_in_memory(srv_cfg, cli_cfg, "hrr.sandbox.test")
            .expect("HelloRetryRequest handshake must succeed with rustls client");
    let w = client_encrypt(&mut client, b"after-hrr");
    est.record_layer.push_rx_ciphertext(&w);
    assert_eq!(
        est.record_layer.try_decrypt_next().unwrap(),
        Some(DecryptedRecord::ApplicationData(b"after-hrr".to_vec()))
    );
}
