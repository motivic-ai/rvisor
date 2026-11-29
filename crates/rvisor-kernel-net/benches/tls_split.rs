#![forbid(unsafe_code)]

//! Reproducible `--release` benchmark for Package T9 production `rvisor_kernel_net::tls`
//! (Option A2 TLS 1.3 warden/worker split backed by `ring = "0.17"`).
//!
//! Run with:
//!   cargo bench -p rvisor-kernel-net --bench tls_split
//!
//! Measures:
//! 1. Remote worker signing hop (`CertificateVerify` over in-process queue vs Unix domain socket IPC).
//! 2. Production `Tls13RecordLayer` single-core throughput (1 KiB, 4 KiB, 16 KiB) across all 3 suites.
//! 3. `TlsConnTable` 1,000- and 10,000-connection snapshot serialize, durable strip, and
//!    lazy vs eager restore pauses + first-packet lazy expansion cost.

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_kernel_net::addr::JobId;
use rvisor_kernel_net::tls::{
    COMPACT_ROW_BYTES, CertId, FULL_ROW_BYTES, PerJobRateLimit, RemoteSigner, SecretBuf,
    SerializableTls13State, SnapshotKind, TLS13_SERVER_VERIFY_PREFIX, Tls13CipherSuite,
    Tls13RecordLayer, TlsConnId, TlsConnTable, TlsSignatureScheme, UnixSocketRemoteSignerServer,
    WorkerPrivateKey, WorkerRemoteSigner,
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
    println!("rvisor-kernel-net::tls (Package T9 Option A2, ring 0.17) Production Benchmark");
    println!("==============================================================================\n");

    bench_remote_signing_hop();
    bench_record_layer_throughput();
    bench_snapshot_and_lazy_restore();
}

fn bench_remote_signing_hop() {
    println!("## 1. Remote Worker Signing Hop (CertificateVerify, 1,000 iters, 100 warmup)");
    println!(
        "{:<42} {:>10} {:>10} {:>10} {:>10}",
        "Variant", "p50 (us)", "p99 (us)", "mean (us)", "min (us)"
    );
    println!("{}", "-".repeat(86));

    let worker = WorkerRemoteSigner::new(PerJobRateLimit {
        burst: 100_000,
        per_second: 1_000_000.0,
        max_queue_depth: 1024,
    });
    let uds = UnixSocketRemoteSignerServer::start_in_temp_dir(Arc::clone(&worker))
        .expect("start UDS signer");
    let uds_client: Arc<dyn RemoteSigner> =
        Arc::new(uds.connect_client().expect("connect UDS client"));
    let inproc_client: Arc<dyn RemoteSigner> = Arc::clone(&worker) as Arc<dyn RemoteSigner>;

    let job_ed = JobId::new(1, 1);
    let job_p256 = JobId::new(1, 2);
    worker.register_key(
        job_ed,
        CertId(1),
        WorkerPrivateKey::generate_ed25519().unwrap(),
    );
    worker.register_key(
        job_p256,
        CertId(2),
        WorkerPrivateKey::generate_ecdsa_p256().unwrap(),
    );

    let mut payload = TLS13_SERVER_VERIFY_PREFIX.to_vec();
    payload.extend_from_slice(&[0x42; 32]);

    struct SignArm<'a> {
        label: &'static str,
        signer: &'a Arc<dyn RemoteSigner>,
        job: JobId,
        cid: CertId,
        scheme: TlsSignatureScheme,
    }

    let arms = [
        SignArm {
            label: "Ed25519 / in-proc WorkerRemoteSigner",
            signer: &inproc_client,
            job: job_ed,
            cid: CertId(1),
            scheme: TlsSignatureScheme::Ed25519,
        },
        SignArm {
            label: "Ed25519 / Unix domain socket IPC",
            signer: &uds_client,
            job: job_ed,
            cid: CertId(1),
            scheme: TlsSignatureScheme::Ed25519,
        },
        SignArm {
            label: "ECDSA P-256 / in-proc WorkerRemoteSigner",
            signer: &inproc_client,
            job: job_p256,
            cid: CertId(2),
            scheme: TlsSignatureScheme::EcdsaSecp256r1Sha256,
        },
        SignArm {
            label: "ECDSA P-256 / Unix domain socket IPC",
            signer: &uds_client,
            job: job_p256,
            cid: CertId(2),
            scheme: TlsSignatureScheme::EcdsaSecp256r1Sha256,
        },
    ];

    let iters = 1_000usize;
    let warmup = 100usize;

    for arm in &arms {
        let SignArm {
            label,
            signer,
            job,
            cid,
            scheme,
        } = *arm;
        for _ in 0..warmup {
            black_box(
                signer
                    .sign_certificate_verify(job, cid, scheme, &payload)
                    .unwrap(),
            );
        }
        let mut samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let sig = signer
                .sign_certificate_verify(job, cid, scheme, &payload)
                .unwrap();
            let dt = t0.elapsed();
            black_box(sig);
            samples.push(dt);
        }
        let st = summarize_us(&mut samples);
        println!(
            "{:<42} {:>10.1} {:>10.1} {:>10.1} {:>10.1}",
            label, st.p50_us, st.p99_us, st.mean_us, st.min_us
        );
    }
    println!();
}

fn bench_record_layer_throughput() {
    println!("## 2. Production Tls13RecordLayer Throughput (ring 0.17, Single Core)");
    println!("    (Encrypt: 256 MiB; Decrypt: 64 MiB pre-encrypted sequential records)");
    println!(
        "{:<28} {:>8} {:>11} {:>11} {:>12}",
        "Cipher Suite", "RecSize", "Enc (Gbps)", "Dec (Gbps)", "Enc+Dec (ns)"
    );
    println!("{}", "-".repeat(76));

    let suites = [
        Tls13CipherSuite::Aes128GcmSha256,
        Tls13CipherSuite::Aes256GcmSha384,
        Tls13CipherSuite::ChaCha20Poly1305Sha256,
    ];
    let record_sizes = [1024usize, 4096usize, 16_384usize];

    for suite in suites {
        let sec = SecretBuf::from_slice(&[0x22; 48][..suite.hash_len()]);
        // Same secret for both directions so enc_layer wire output feeds dec_layer cleanly.
        let state = SerializableTls13State::from_traffic_secrets(suite, &sec, &sec, 0, 0);

        for &rec_size in &record_sizes {
            let mut warm_enc = Tls13RecordLayer::from_state(state.clone()).unwrap();
            let mut warm_dec = Tls13RecordLayer::from_state(state.clone()).unwrap();

            let plaintext = vec![0xA5u8; rec_size];
            let rec_wire_len = 5 + rec_size + 1 + 16;
            let mut wire = vec![0u8; rec_wire_len];

            for _ in 0..256 {
                let n = warm_enc
                    .encrypt_record_in_place(&plaintext, &mut wire)
                    .unwrap();
                let p = warm_dec.decrypt_record_in_place(&mut wire[..n]).unwrap();
                black_box(p);
            }

            let enc_total_bytes = 256 * 1024 * 1024;
            let enc_iters = enc_total_bytes / rec_size;
            let mut enc_only = Tls13RecordLayer::from_state(state.clone()).unwrap();
            let t_enc = Instant::now();
            for _ in 0..enc_iters {
                let n = enc_only
                    .encrypt_record_in_place(black_box(&plaintext), &mut wire)
                    .unwrap();
                black_box(n);
            }
            let d_enc = t_enc.elapsed();
            let enc_gbps = (enc_total_bytes as f64 * 8.0) / d_enc.as_secs_f64() / 1e9;

            let dec_total_bytes = 64 * 1024 * 1024;
            let dec_iters = dec_total_bytes / rec_size;
            let mut pre_encrypted = vec![0u8; dec_iters * rec_wire_len];
            let mut prep_enc = Tls13RecordLayer::from_state(state.clone()).unwrap();
            for k in 0..dec_iters {
                let slice = &mut pre_encrypted[k * rec_wire_len..(k + 1) * rec_wire_len];
                prep_enc.encrypt_record_in_place(&plaintext, slice).unwrap();
            }

            let mut dec_only = Tls13RecordLayer::from_state(state.clone()).unwrap();
            let t_dec = Instant::now();
            for k in 0..dec_iters {
                let slice = &mut pre_encrypted[k * rec_wire_len..(k + 1) * rec_wire_len];
                let p = dec_only.decrypt_record_in_place(slice).unwrap();
                black_box(p);
            }
            let d_dec = t_dec.elapsed();
            let dec_gbps = (dec_total_bytes as f64 * 8.0) / d_dec.as_secs_f64() / 1e9;

            let enc_ns = d_enc.as_secs_f64() * 1e9 / (enc_iters as f64);
            let dec_ns = d_dec.as_secs_f64() * 1e9 / (dec_iters as f64);

            println!(
                "{:<28} {:>6} B {:>11.2} {:>11.2} {:>12.1}",
                suite.name(),
                rec_size,
                enc_gbps,
                dec_gbps,
                enc_ns + dec_ns
            );
        }
    }
    println!();
}

fn bench_snapshot_and_lazy_restore() {
    println!("## 3. TlsConnTable Snapshot Serialize, Durable Strip & Lazy vs Eager Restore");
    println!(
        "    In-memory SerializableTls13State size : {} bytes",
        std::mem::size_of::<SerializableTls13State>()
    );
    println!(
        "    Compact table row (secrets + seqs)    : {} bytes/conn",
        COMPACT_ROW_BYTES
    );
    println!(
        "    Full table row (+ pre-derived key/iv) : {} bytes/conn",
        FULL_ROW_BYTES
    );
    println!();
    println!(
        "{:<56} {:>8} {:>11} {:>13}",
        "Operation", "Conns", "Total (ms)", "Per-conn (ns)"
    );
    println!("{}", "-".repeat(92));

    let suite = Tls13CipherSuite::Aes128GcmSha256;

    for &count in &[1_000usize, 10_000usize] {
        let mut table = TlsConnTable::with_capacity(count);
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
            table.insert_state(st, false).unwrap();
        }

        // Transient serialize (compact 120 B/conn)
        let t0 = Instant::now();
        let compact_snap = table.snapshot_compact(SnapshotKind::Transient);
        let dt = t0.elapsed();
        black_box(&compact_snap.entries.len());
        print_row("Transient serialize (compact 120 B/conn)", count, dt);

        // Transient serialize (full 216 B/conn)
        let t0 = Instant::now();
        let full_snap = table.snapshot_full(SnapshotKind::Transient);
        let dt = t0.elapsed();
        black_box(&full_snap.entries.len());
        print_row("Transient serialize (full 216 B/conn)", count, dt);

        // Durable strip + serialize (full 216 B/conn)
        let t0 = Instant::now();
        let dur_full = table.snapshot_full(SnapshotKind::Durable);
        let dt = t0.elapsed();
        black_box(&dur_full.entries.len());
        print_row(
            "Durable strip + serialize (full 216 B Reset rows)",
            count,
            dt,
        );

        // Durable strip + serialize (compact 120 B/conn)
        let t0 = Instant::now();
        let dur_compact = table.snapshot_compact(SnapshotKind::Durable);
        let dt = t0.elapsed();
        black_box(&dur_compact.entries.len());
        print_row(
            "Durable strip + serialize (compact 120 B Reset rows)",
            count,
            dt,
        );

        // Transient restore — LAZY full (216 B, 0 AEAD expansions at restore)
        let t0 = Instant::now();
        let mut lazy_full = TlsConnTable::restore_full_lazy(&full_snap, true).unwrap();
        let dt = t0.elapsed();
        assert_eq!(lazy_full.expanded_cipher_count(), 0);
        print_row("Transient restore (full 216 B, LAZY AEAD)", count, dt);

        // Transient restore — LAZY compact (120 B, 0 HKDF & 0 AEAD at restore)
        let t0 = Instant::now();
        let mut lazy_compact = TlsConnTable::restore_compact_lazy(&compact_snap, true).unwrap();
        let dt = t0.elapsed();
        assert_eq!(lazy_compact.expanded_cipher_count(), 0);
        print_row(
            "Transient restore (compact 120 B, LAZY HKDF+AEAD)",
            count,
            dt,
        );

        // Transient restore — EAGER full (216 B + ring AEAD expand all conns)
        let t0 = Instant::now();
        let eager_full = TlsConnTable::restore_full_eager(&full_snap, true).unwrap();
        let dt = t0.elapsed();
        assert_eq!(eager_full.expanded_cipher_count(), count);
        print_row("Transient restore (full 216 B, EAGER ring AEAD)", count, dt);

        // Transient restore — EAGER compact (120 B + HKDF + ring AEAD expand all conns)
        let t0 = Instant::now();
        let eager_compact = TlsConnTable::restore_compact_eager(&compact_snap, true).unwrap();
        let dt = t0.elapsed();
        assert_eq!(eager_compact.expanded_cipher_count(), count);
        print_row(
            "Transient restore (compact 120 B, EAGER HKDF+ring)",
            count,
            dt,
        );

        // First-packet lazy expansion cost on 1,000 connections (after commit_standby_all)
        if count == 1_000 {
            lazy_full.commit_standby_all();
            let t0 = Instant::now();
            for i in 0..count {
                let w = lazy_full
                    .encrypt_app_data(TlsConnId(i as u32), b"wake")
                    .unwrap();
                black_box(w);
            }
            let dt = t0.elapsed();
            assert_eq!(lazy_full.expanded_cipher_count(), count);
            print_row("First-packet lazy TX expand (from full 216 B)", count, dt);

            lazy_compact.commit_standby_all();
            let t0 = Instant::now();
            for i in 0..count {
                let w = lazy_compact
                    .encrypt_app_data(TlsConnId(i as u32), b"wake")
                    .unwrap();
                black_box(w);
            }
            let dt = t0.elapsed();
            assert_eq!(lazy_compact.expanded_cipher_count(), count);
            print_row(
                "First-packet lazy TX expand (from compact 120 B)",
                count,
                dt,
            );
        }
        println!("{}", "-".repeat(92));
    }
}

fn print_row(label: &str, count: usize, dt: Duration) {
    println!(
        "{:<56} {:>8} {:>11.3} {:>13.1}",
        label,
        count,
        dt.as_secs_f64() * 1e3,
        dt.as_secs_f64() * 1e9 / (count as f64)
    );
}
