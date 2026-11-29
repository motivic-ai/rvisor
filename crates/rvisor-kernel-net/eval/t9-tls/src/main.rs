#![forbid(unsafe_code)]

//! Reproducible benchmark harness for rvisor Package T9 (TLS 1.3 warden/worker split).
//!
//! Run with:
//!   `cargo run --release`
//!
//! Measures:
//! 1. TLS 1.3 handshake latency (p50, p99, mean) with remote worker signing hop:
//!    - Option A1 (`rustls 0.23` with `aws-lc-rs` and `ring`) vs Option A2 (custom RFC 8446 server)
//!    - Ed25519 vs ECDSA P-256
//!    - In-process channel vs real Unix domain socket IPC
//! 2. Record-layer throughput (Gbps, ns/record) at 1 KiB, 4 KiB, and 16 KiB:
//!    - AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305
//!    - `aws-lc-rs` vs `ring` vs `rustcrypto` vs zero-dep `#![forbid(unsafe_code)]` ChaCha20-Poly1305
//! 3. Snapshot serialize + restore pause for 1,000 and 10,000 live TLS 1.3 connections
//!    + exact bytes per connection (compact 120 B vs full 216 B vs durable strip).

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::{ClientConnection, server::UnbufferedServerConnection};
use rustls_pki_types::ServerName;

use t9_tls_eval::certs::{generate_ecdsa_p256_cert, generate_ed25519_cert};
use t9_tls_eval::crypto_backend::{AeadBackend, SecretBuf, Tls13CipherSuite};
use t9_tls_eval::custom_tls13::{CustomTls13Config, CustomTls13ServerHandshake, EcdheBackend};
use t9_tls_eval::record_layer::{
    COMPACT_ROW_BYTES, FULL_ROW_BYTES, SerializableTls13State, SnapshotKind, Tls13RecordLayer,
};
use t9_tls_eval::rustls_candidate::{
    RustlsProvider, build_rustls_client_config, build_rustls_server_config,
    drive_unbuffered_rustls_to_record_layer, extract_unbuffered_rustls,
};
use t9_tls_eval::worker_signer::{
    CertId, PerSandboxRateLimit, RemoteSignerClient, SandboxId, TLS13_SERVER_VERIFY_PREFIX,
    TlsSignatureScheme, UnixSocketRemoteSignerServer, WorkerRemoteSigner,
};

struct LatencyStats {
    p50_us: f64,
    p99_us: f64,
    mean_us: f64,
    min_us: f64,
}

fn summarize_us(samples: &mut [Duration]) -> LatencyStats {
    samples.sort_unstable();
    let n = samples.len();
    let p50 = samples[n / 2].as_secs_f64() * 1e6;
    let p99 = samples[((n * 99) / 100).min(n - 1)].as_secs_f64() * 1e6;
    let sum: f64 = samples.iter().map(|d| d.as_secs_f64() * 1e6).sum();
    let min = samples[0].as_secs_f64() * 1e6;
    LatencyStats {
        p50_us: p50,
        p99_us: p99,
        mean_us: sum / (n as f64),
        min_us: min,
    }
}

fn main() {
    println!("==============================================================================");
    println!("rvisor Package T9 — TLS 1.3 Warden/Worker Split Benchmark");
    println!("==============================================================================\n");

    bench_remote_signing_hop();
    bench_handshakes();
    bench_record_layer_throughput();
    bench_snapshot_scale();
}

fn bench_remote_signing_hop() {
    println!("## 1a. Isolated Remote Worker Signing Hop (CertificateVerify)");
    println!(
        "{:<42} {:>10} {:>10} {:>10} {:>10}",
        "Variant", "p50 (us)", "p99 (us)", "mean (us)", "min (us)"
    );
    println!("{}", "-".repeat(86));

    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit {
        burst: 100_000,
        per_second: 1_000_000.0,
        max_queue_depth: 1024,
    });
    let uds = UnixSocketRemoteSignerServer::start(Arc::clone(&worker)).unwrap();
    let ed_cert = generate_ed25519_cert("bench.sandbox.test");
    let p256_cert = generate_ecdsa_p256_cert("bench.sandbox.test");
    worker.register_key(SandboxId(1), CertId(1), ed_cert.private_key);
    worker.register_key(SandboxId(2), CertId(2), p256_cert.private_key);

    let mut payload = TLS13_SERVER_VERIFY_PREFIX.to_vec();
    payload.extend_from_slice(&[0x42; 32]);

    let clients: Vec<(&str, Arc<dyn RemoteSignerClient>)> = vec![
        (
            "Ed25519 / in-proc channel queue",
            Arc::new(worker.channel_client(SandboxId(1), CertId(1), TlsSignatureScheme::Ed25519)),
        ),
        (
            "Ed25519 / Unix domain socket IPC",
            Arc::new(
                uds.connect_client(SandboxId(1), CertId(1), TlsSignatureScheme::Ed25519)
                    .unwrap(),
            ),
        ),
        (
            "ECDSA P-256 / in-proc channel queue",
            Arc::new(worker.channel_client(
                SandboxId(2),
                CertId(2),
                TlsSignatureScheme::EcdsaSecp256r1Sha256,
            )),
        ),
        (
            "ECDSA P-256 / Unix domain socket IPC",
            Arc::new(
                uds.connect_client(
                    SandboxId(2),
                    CertId(2),
                    TlsSignatureScheme::EcdsaSecp256r1Sha256,
                )
                .unwrap(),
            ),
        ),
    ];

    let iters = 1000;
    let warmup = 100;
    for (name, cli) in clients {
        for _ in 0..warmup {
            black_box(cli.sign_certificate_verify(&payload).unwrap());
        }
        let mut samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let sig = cli.sign_certificate_verify(&payload).unwrap();
            let dt = t0.elapsed();
            black_box(sig);
            samples.push(dt);
        }
        let st = summarize_us(&mut samples);
        println!(
            "{:<42} {:>10.1} {:>10.1} {:>10.1} {:>10.1}",
            name, st.p50_us, st.p99_us, st.mean_us, st.min_us
        );
    }
    println!();
}

fn bench_handshakes() {
    println!("## 1b. Full TLS 1.3 Server Handshake Latency (Warden + Remote Worker Signing Hop)");
    println!(
        "    (Measures server-side handshake + remote signing + transition to serializable record layer;"
    );
    println!("     total client+server CPU in parentheses)");
    println!(
        "{:<54} {:>10} {:>10} {:>10} {:>12}",
        "Candidate / Backend / Key / IPC", "srv p50", "srv p99", "srv mean", "tot p50 (us)"
    );
    println!("{}", "-".repeat(100));

    let worker = WorkerRemoteSigner::new(PerSandboxRateLimit {
        burst: 100_000,
        per_second: 1_000_000.0,
        max_queue_depth: 1024,
    });
    let uds = UnixSocketRemoteSignerServer::start(Arc::clone(&worker)).unwrap();
    let ed_cert = generate_ed25519_cert("bench.sandbox.test");
    let p256_cert = generate_ecdsa_p256_cert("bench.sandbox.test");
    worker.register_key(SandboxId(10), CertId(1), ed_cert.private_key.clone());
    worker.register_key(SandboxId(11), CertId(2), p256_cert.private_key.clone());

    let iters = 500;
    let warmup = 50;

    // --- Option A1 arms (UnbufferedServerConnection + dangerous_into_kernel_connection) ---
    let a1_arms: Vec<(&str, RustlsProvider, bool, bool)> = vec![
        (
            "A1 rustls(aws-lc-rs) / Ed25519 / channel",
            RustlsProvider::AwsLcRs,
            true,
            false,
        ),
        (
            "A1 rustls(aws-lc-rs) / Ed25519 / UDS IPC",
            RustlsProvider::AwsLcRs,
            true,
            true,
        ),
        (
            "A1 rustls(aws-lc-rs) / P-256   / channel",
            RustlsProvider::AwsLcRs,
            false,
            false,
        ),
        (
            "A1 rustls(aws-lc-rs) / P-256   / UDS IPC",
            RustlsProvider::AwsLcRs,
            false,
            true,
        ),
        (
            "A1 rustls(ring)      / Ed25519 / channel",
            RustlsProvider::Ring,
            true,
            false,
        ),
        (
            "A1 rustls(ring)      / P-256   / channel",
            RustlsProvider::Ring,
            false,
            false,
        ),
    ];

    for (label, provider, is_ed, use_uds) in a1_arms {
        let (sb, cid, cert_der, scheme) = if is_ed {
            (
                SandboxId(10),
                CertId(1),
                ed_cert.cert_der.clone(),
                TlsSignatureScheme::Ed25519,
            )
        } else {
            (
                SandboxId(11),
                CertId(2),
                p256_cert.cert_der.clone(),
                TlsSignatureScheme::EcdsaSecp256r1Sha256,
            )
        };
        let signer: Arc<dyn RemoteSignerClient> = if use_uds {
            Arc::new(uds.connect_client(sb, cid, scheme).unwrap())
        } else {
            Arc::new(worker.channel_client(sb, cid, scheme))
        };
        let srv_cfg = build_rustls_server_config(provider, vec![cert_der.clone()], signer, None);
        let cli_cfg =
            build_rustls_client_config(provider, cert_der, Some(Tls13CipherSuite::Aes128GcmSha256));

        let mut srv_samples = Vec::with_capacity(iters);
        let mut tot_samples = Vec::with_capacity(iters);

        for i in 0..(warmup + iters) {
            let t_tot = Instant::now();
            let mut client = ClientConnection::new(
                Arc::clone(&cli_cfg),
                ServerName::try_from("bench.sandbox.test".to_owned()).unwrap(),
            )
            .unwrap();
            let mut incoming = Vec::with_capacity(1024);
            let mut outgoing = Vec::with_capacity(2048);
            let mut early = Vec::new();
            client.write_tls(&mut incoming).unwrap();

            // Server flight 1
            let t_s1 = Instant::now();
            let mut server = UnbufferedServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let _ = drive_unbuffered_rustls_to_record_layer(
                &mut server,
                &mut incoming,
                &mut outgoing,
                &mut early,
            )
            .unwrap();
            let d_s1 = t_s1.elapsed();

            // Client flight 2
            client.read_tls(&mut outgoing.as_slice()).unwrap();
            client.process_new_packets().unwrap();
            outgoing.clear();
            while client.wants_write() {
                client.write_tls(&mut incoming).unwrap();
            }

            // Server flight 2 + secret extraction + record layer build
            let t_s2 = Instant::now();
            let done = drive_unbuffered_rustls_to_record_layer(
                &mut server,
                &mut incoming,
                &mut outgoing,
                &mut early,
            )
            .unwrap();
            assert!(done);
            let out = extract_unbuffered_rustls(server, early, incoming, provider.aead_backend())
                .unwrap();
            let d_s2 = t_s2.elapsed();
            let d_tot = t_tot.elapsed();
            black_box(out.record_layer.write_seq());

            if i >= warmup {
                srv_samples.push(d_s1 + d_s2);
                tot_samples.push(d_tot);
            }
        }
        let srv_st = summarize_us(&mut srv_samples);
        let tot_st = summarize_us(&mut tot_samples);
        println!(
            "{:<54} {:>10.1} {:>10.1} {:>10.1} {:>12.1}",
            label, srv_st.p50_us, srv_st.p99_us, srv_st.mean_us, tot_st.p50_us
        );
    }

    // --- Option A2 arms (Custom RFC 8446 TLS 1.3 Server) ---
    let a2_arms: Vec<(&str, AeadBackend, EcdheBackend, bool, bool)> = vec![
        (
            "A2 custom(dalek+rustcrypto) / Ed25519 / channel",
            AeadBackend::RustCrypto,
            EcdheBackend::PureRustDalek,
            true,
            false,
        ),
        (
            "A2 custom(dalek+rustcrypto) / Ed25519 / UDS IPC",
            AeadBackend::RustCrypto,
            EcdheBackend::PureRustDalek,
            true,
            true,
        ),
        (
            "A2 custom(dalek+rustcrypto) / P-256   / channel",
            AeadBackend::RustCrypto,
            EcdheBackend::PureRustDalek,
            false,
            false,
        ),
        (
            "A2 custom(dalek+rustcrypto) / P-256   / UDS IPC",
            AeadBackend::RustCrypto,
            EcdheBackend::PureRustDalek,
            false,
            true,
        ),
        (
            "A2 custom(ring+aws-lc-rs)   / Ed25519 / channel",
            AeadBackend::AwsLcRs,
            EcdheBackend::Ring,
            true,
            false,
        ),
        (
            "A2 custom(ring+ring)        / Ed25519 / channel",
            AeadBackend::Ring,
            EcdheBackend::Ring,
            true,
            false,
        ),
        (
            "A2 custom(dalek+aws-lc-rs)  / Ed25519 / channel",
            AeadBackend::AwsLcRs,
            EcdheBackend::PureRustDalek,
            true,
            false,
        ),
    ];

    for (label, aead_b, ecdhe_b, is_ed, use_uds) in a2_arms {
        let (sb, cid, cert_der, scheme) = if is_ed {
            (
                SandboxId(10),
                CertId(1),
                ed_cert.cert_der.clone(),
                TlsSignatureScheme::Ed25519,
            )
        } else {
            (
                SandboxId(11),
                CertId(2),
                p256_cert.cert_der.clone(),
                TlsSignatureScheme::EcdsaSecp256r1Sha256,
            )
        };
        let signer: Arc<dyn RemoteSignerClient> = if use_uds {
            Arc::new(uds.connect_client(sb, cid, scheme).unwrap())
        } else {
            Arc::new(worker.channel_client(sb, cid, scheme))
        };
        let srv_cfg =
            CustomTls13Config::new(vec![cert_der.as_ref().to_vec()], signer, aead_b, ecdhe_b);
        let cli_cfg = build_rustls_client_config(
            RustlsProvider::AwsLcRs,
            cert_der,
            Some(Tls13CipherSuite::Aes128GcmSha256),
        );

        let mut srv_samples = Vec::with_capacity(iters);
        let mut tot_samples = Vec::with_capacity(iters);

        for i in 0..(warmup + iters) {
            let t_tot = Instant::now();
            let mut client = ClientConnection::new(
                Arc::clone(&cli_cfg),
                ServerName::try_from("bench.sandbox.test".to_owned()).unwrap(),
            )
            .unwrap();
            let mut c2s = Vec::with_capacity(1024);
            client.write_tls(&mut c2s).unwrap();

            // Server flight 1
            let t_s1 = Instant::now();
            let mut server = CustomTls13ServerHandshake::new(srv_cfg.clone());
            server.feed_rx(&c2s);
            assert!(server.poll().unwrap().is_none());
            let s2c = server.take_tx();
            let d_s1 = t_s1.elapsed();

            // Client flight 2
            client.read_tls(&mut s2c.as_slice()).unwrap();
            client.process_new_packets().unwrap();
            c2s.clear();
            while client.wants_write() {
                client.write_tls(&mut c2s).unwrap();
            }

            // Server flight 2 -> direct Tls13RecordLayer with full traffic secrets
            let t_s2 = Instant::now();
            server.feed_rx(&c2s);
            let est = server.poll().unwrap().expect("handshake done");
            let d_s2 = t_s2.elapsed();
            let d_tot = t_tot.elapsed();
            black_box(est.record_layer.write_seq());

            if i >= warmup {
                srv_samples.push(d_s1 + d_s2);
                tot_samples.push(d_tot);
            }
        }
        let srv_st = summarize_us(&mut srv_samples);
        let tot_st = summarize_us(&mut tot_samples);
        println!(
            "{:<54} {:>10.1} {:>10.1} {:>10.1} {:>12.1}",
            label, srv_st.p50_us, srv_st.p99_us, srv_st.mean_us, tot_st.p50_us
        );
    }
    println!();
}

fn bench_record_layer_throughput() {
    println!("## 2. TLS 1.3 Record-Layer Throughput (Encrypt & Decrypt, Single Core)");
    println!(
        "{:<26} {:<18} {:>8} {:>11} {:>11} {:>12}",
        "Cipher Suite", "Backend", "RecSize", "Enc (Gbps)", "Dec (Gbps)", "Enc+Dec (ns)"
    );
    println!("{}", "-".repeat(92));

    let arms: Vec<(Tls13CipherSuite, AeadBackend)> = vec![
        (Tls13CipherSuite::Aes128GcmSha256, AeadBackend::AwsLcRs),
        (Tls13CipherSuite::Aes128GcmSha256, AeadBackend::Ring),
        (Tls13CipherSuite::Aes128GcmSha256, AeadBackend::RustCrypto),
        (Tls13CipherSuite::Aes256GcmSha384, AeadBackend::AwsLcRs),
        (Tls13CipherSuite::Aes256GcmSha384, AeadBackend::Ring),
        (Tls13CipherSuite::Aes256GcmSha384, AeadBackend::RustCrypto),
        (
            Tls13CipherSuite::ChaCha20Poly1305Sha256,
            AeadBackend::AwsLcRs,
        ),
        (Tls13CipherSuite::ChaCha20Poly1305Sha256, AeadBackend::Ring),
        (
            Tls13CipherSuite::ChaCha20Poly1305Sha256,
            AeadBackend::RustCrypto,
        ),
        (
            Tls13CipherSuite::ChaCha20Poly1305Sha256,
            AeadBackend::PureRustZeroDep,
        ),
    ];

    let record_sizes = [1024usize, 4096usize, 16_384usize];

    for (suite, backend) in arms {
        let client_sec = SecretBuf::from_slice(&[0x11; 48][..suite.hash_len()]);
        let server_sec = SecretBuf::from_slice(&[0x22; 48][..suite.hash_len()]);

        // Notice: tx uses server_sec and rx uses client_sec. To benchmark encrypt+decrypt
        // with matching keys in a single record layer, pass the same secret for both sides.
        let state =
            SerializableTls13State::from_traffic_secrets(suite, &server_sec, &server_sec, 0, 0);
        let _ = client_sec;

        for &rec_size in &record_sizes {
            let mut enc_layer = Tls13RecordLayer::from_state(state.clone(), backend).unwrap();
            let mut dec_layer = Tls13RecordLayer::from_state(state.clone(), backend).unwrap();

            let total_bytes: usize = if backend == AeadBackend::PureRustZeroDep {
                32 * 1024 * 1024 // 32 MiB for pure-Rust baseline
            } else {
                256 * 1024 * 1024 // 256 MiB for hardware/crate backends
            };
            let iters = total_bytes / rec_size;

            let plaintext = vec![0xA5u8; rec_size];
            let mut wire = vec![0u8; 5 + rec_size + 1 + 16];

            // Warmup
            for _ in 0..256 {
                let n = enc_layer
                    .bench_encrypt_in_place(&plaintext, &mut wire)
                    .unwrap();
                let p = dec_layer.bench_decrypt_in_place(&mut wire[..n]).unwrap();
                black_box(p);
            }

            // Reset layers for clean encrypt measurement
            let mut enc_only = Tls13RecordLayer::from_state(state.clone(), backend).unwrap();
            let t_enc = Instant::now();
            for _ in 0..iters {
                let n = enc_only
                    .bench_encrypt_in_place(black_box(&plaintext), &mut wire)
                    .unwrap();
                black_box(n);
            }
            let d_enc = t_enc.elapsed();
            let enc_gbps = (total_bytes as f64 * 8.0) / d_enc.as_secs_f64() / 1e9;

            // Pre-encrypt a ring of 64 distinct records? Better: measure decrypt with seq reset per
            // batch OR measure paired encrypt-then-decrypt with exact incrementing seq and subtract?
            // Even cleaner & exact: encrypt 1 record at seq=0 and reset read_seq via fresh decryptor?
            // No, resetting seq per record adds overhead; instead encrypt N records into a buffer
            // of 64 MiB (or 32 MiB) once, then decrypt all of them sequentially with real incrementing seq!
            let dec_total_bytes: usize = if backend == AeadBackend::PureRustZeroDep {
                32 * 1024 * 1024
            } else {
                64 * 1024 * 1024
            };
            let dec_iters = dec_total_bytes / rec_size;
            let rec_wire_len = 5 + rec_size + 1 + 16;
            let mut pre_encrypted = vec![0u8; dec_iters * rec_wire_len];
            let mut prep_enc = Tls13RecordLayer::from_state(state.clone(), backend).unwrap();
            for k in 0..dec_iters {
                let slice = &mut pre_encrypted[k * rec_wire_len..(k + 1) * rec_wire_len];
                prep_enc.bench_encrypt_in_place(&plaintext, slice).unwrap();
            }

            let mut dec_only = Tls13RecordLayer::from_state(state.clone(), backend).unwrap();
            let t_dec = Instant::now();
            for k in 0..dec_iters {
                let slice = &mut pre_encrypted[k * rec_wire_len..(k + 1) * rec_wire_len];
                let p = dec_only.bench_decrypt_in_place(slice).unwrap();
                black_box(p);
            }
            let d_dec = t_dec.elapsed();
            let dec_gbps = (dec_total_bytes as f64 * 8.0) / d_dec.as_secs_f64() / 1e9;

            let enc_ns = d_enc.as_secs_f64() * 1e9 / (iters as f64);
            let dec_ns = d_dec.as_secs_f64() * 1e9 / (dec_iters as f64);

            println!(
                "{:<26} {:<18} {:>6} B {:>11.2} {:>11.2} {:>12.1}",
                suite.name(),
                backend.name(),
                rec_size,
                enc_gbps,
                dec_gbps,
                enc_ns + dec_ns
            );
        }
    }
    println!();
}

fn bench_snapshot_scale() {
    println!(
        "## 3. Snapshot Serialize + Restore Pause (1,000 and 10,000 Live TLS 1.3 Connections)"
    );
    println!(
        "    In-memory SerializableTls13State size : {} bytes",
        std::mem::size_of::<SerializableTls13State>()
    );
    println!(
        "    Compact table row (secrets + seqs)    : {} bytes/conn (Option A2; HKDF on restore)",
        COMPACT_ROW_BYTES
    );
    println!(
        "    Full table row (+ pre-derived key/iv) : {} bytes/conn (skips HKDF on restore; supports A1 & A2)",
        FULL_ROW_BYTES
    );
    println!();
    println!(
        "{:<54} {:>10} {:>12} {:>12}",
        "Operation", "Conns", "Total (ms)", "Per-conn (ns)"
    );
    println!("{}", "-".repeat(92));

    let suite = Tls13CipherSuite::Aes128GcmSha256;

    for &count in &[1_000usize, 10_000usize] {
        // Build `count` distinct active TLS 1.3 record layers.
        let mut layers = Vec::with_capacity(count);
        for i in 0..count {
            let mut csec = [0u8; 32];
            let mut ssec = [0u8; 32];
            csec[..8].copy_from_slice(&(i as u64).to_le_bytes());
            ssec[..8].copy_from_slice(&((i as u64) ^ 0x5555_AAAA).to_le_bytes());
            csec[8] = 0xCC;
            ssec[8] = 0xDD;
            let st = SerializableTls13State::from_traffic_secrets(
                suite,
                &SecretBuf::from_slice(&csec),
                &SecretBuf::from_slice(&ssec),
                (i as u64) * 3 + 7,
                (i as u64) * 5 + 11,
            );
            layers.push(Tls13RecordLayer::from_state(st, AeadBackend::AwsLcRs).unwrap());
        }

        // 3a: Transient serialize (Compact 120 B/conn)
        let mut compact_rows = Vec::with_capacity(count);
        let t0 = Instant::now();
        for l in &layers {
            compact_rows.push(
                l.snapshot(SnapshotKind::Transient)
                    .encode_compact()
                    .unwrap(),
            );
        }
        let dt = t0.elapsed();
        black_box(&compact_rows);
        println!(
            "{:<54} {:>10} {:>12.3} {:>12.1}",
            "Transient serialize (compact 120 B/conn)",
            count,
            dt.as_secs_f64() * 1e3,
            dt.as_secs_f64() * 1e9 / (count as f64)
        );

        // 3b: Transient serialize (Full 216 B/conn)
        let mut full_rows = Vec::with_capacity(count);
        let t0 = Instant::now();
        for l in &layers {
            full_rows.push(
                l.snapshot(SnapshotKind::Transient)
                    .encode_full(SnapshotKind::Transient),
            );
        }
        let dt = t0.elapsed();
        black_box(&full_rows);
        println!(
            "{:<54} {:>10} {:>12.3} {:>12.1}",
            "Transient serialize (full 216 B/conn)",
            count,
            dt.as_secs_f64() * 1e3,
            dt.as_secs_f64() * 1e9 / (count as f64)
        );

        // 3c: Durable serialize (strip + zeroize secrets, 216 B/conn)
        let mut durable_rows = Vec::with_capacity(count);
        let t0 = Instant::now();
        for l in &layers {
            durable_rows.push(
                l.snapshot(SnapshotKind::Durable)
                    .encode_full(SnapshotKind::Durable),
            );
        }
        let dt = t0.elapsed();
        black_box(&durable_rows);
        println!(
            "{:<54} {:>10} {:>12.3} {:>12.1}",
            "Durable strip + serialize (zeroed Reset rows)",
            count,
            dt.as_secs_f64() * 1e3,
            dt.as_secs_f64() * 1e9 / (count as f64)
        );

        // 3d: Transient restore — LAZY cipher init (decode full 216 B row only; rebuild AEAD on first packet!)
        let mut decoded_lazy = Vec::with_capacity(count);
        let t0 = Instant::now();
        for row in &full_rows {
            decoded_lazy.push(SerializableTls13State::decode_full(row).unwrap());
        }
        let dt = t0.elapsed();
        black_box(&decoded_lazy);
        println!(
            "{:<54} {:>10} {:>12.3} {:>12.1}",
            "Transient restore (full 216 B, LAZY AEAD init)",
            count,
            dt.as_secs_f64() * 1e3,
            dt.as_secs_f64() * 1e9 / (count as f64)
        );

        // 3e: Transient restore — EAGER full row (decode 216 B + aws-lc-rs AEAD key expand, NO HKDF)
        let mut restored_eager_full = Vec::with_capacity(count);
        let t0 = Instant::now();
        for row in &full_rows {
            let st = SerializableTls13State::decode_full(row).unwrap();
            restored_eager_full
                .push(Tls13RecordLayer::from_state(st, AeadBackend::AwsLcRs).unwrap());
        }
        let dt = t0.elapsed();
        black_box(&restored_eager_full);
        println!(
            "{:<54} {:>10} {:>12.3} {:>12.1}",
            "Transient restore (full 216 B, EAGER aws-lc-rs)",
            count,
            dt.as_secs_f64() * 1e3,
            dt.as_secs_f64() * 1e9 / (count as f64)
        );

        // 3f: Transient restore — EAGER compact row (decode 120 B + HKDF + aws-lc-rs AEAD expand)
        let mut restored_eager_compact = Vec::with_capacity(count);
        let t0 = Instant::now();
        for row in &compact_rows {
            let st = SerializableTls13State::decode_compact(row).unwrap();
            restored_eager_compact
                .push(Tls13RecordLayer::from_state(st, AeadBackend::AwsLcRs).unwrap());
        }
        let dt = t0.elapsed();
        black_box(&restored_eager_compact);
        println!(
            "{:<54} {:>10} {:>12.3} {:>12.1}",
            "Transient restore (compact 120 B, HKDF + aws-lc-rs)",
            count,
            dt.as_secs_f64() * 1e3,
            dt.as_secs_f64() * 1e9 / (count as f64)
        );

        // 3g: Transient restore — EAGER full row with ring
        let mut restored_ring = Vec::with_capacity(count);
        let t0 = Instant::now();
        for row in &full_rows {
            let st = SerializableTls13State::decode_full(row).unwrap();
            restored_ring.push(Tls13RecordLayer::from_state(st, AeadBackend::Ring).unwrap());
        }
        let dt = t0.elapsed();
        black_box(&restored_ring);
        println!(
            "{:<54} {:>10} {:>12.3} {:>12.1}",
            "Transient restore (full 216 B, EAGER ring)",
            count,
            dt.as_secs_f64() * 1e3,
            dt.as_secs_f64() * 1e9 / (count as f64)
        );

        // 3h: Transient restore — EAGER full row with RustCrypto
        let mut restored_rc = Vec::with_capacity(count);
        let t0 = Instant::now();
        for row in &full_rows {
            let st = SerializableTls13State::decode_full(row).unwrap();
            restored_rc.push(Tls13RecordLayer::from_state(st, AeadBackend::RustCrypto).unwrap());
        }
        let dt = t0.elapsed();
        black_box(&restored_rc);
        println!(
            "{:<54} {:>10} {:>12.3} {:>12.1}",
            "Transient restore (full 216 B, EAGER rustcrypto)",
            count,
            dt.as_secs_f64() * 1e3,
            dt.as_secs_f64() * 1e9 / (count as f64)
        );
        println!("{}", "-".repeat(92));
    }
}
