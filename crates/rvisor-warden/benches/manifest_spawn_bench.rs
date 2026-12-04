#![forbid(unsafe_code)]

//! Spawn-to-Ready latency through `rvisor-worker`: cold boot vs clone from a manifest.
//!
//! Run with:
//! `cargo bench -p rvisor-warden --bench manifest_spawn_bench`

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "../tests/support/manifest_spawn.rs"]
mod support;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_protocol::{
        BlobId, JobId, PlacementEpoch, ReadyOutcome, SnapshotMode, SnapshotStatus, SpawnMode,
        SpawnSource,
    };

    use super::support::{ControlPlane, TempDir, item, put_spinloop_spec, worker_config};

    fn percentile_ms(sorted: &[Duration], pct: usize) -> f64 {
        let rank = (sorted.len() * pct).div_ceil(100).max(1);
        sorted[rank - 1].as_secs_f64() * 1e3
    }

    pub fn run() {
        let iters: u64 = if cfg!(debug_assertions) { 3 } else { 100 };
        let trials = 3;
        let tmp = TempDir::new("rvisor-s6-bench");
        let spec = put_spinloop_spec(&tmp.0.join("blobs"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = worker_config(listener.local_addr().unwrap(), &tmp.0, None);
        let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
        let mut cp = ControlPlane::accept(&listener, rvisor_protocol::PROTOCOL_VERSION);
        let lease = cp.lease_term;
        let e1 = PlacementEpoch(1);

        let template = JobId::new(9, 0);
        let cold = SpawnSource::ColdBoot { spec };
        cp.spawn(
            lease,
            vec![item(0x01, template, e1, cold, SpawnMode::Clone)],
            1,
        );
        assert!(matches!(cp.ready(template, e1), ReadyOutcome::Ready { .. }));
        thread::sleep(Duration::from_millis(200));
        let snap = cp.snapshot(template, e1, SnapshotMode::Fork, 2);
        assert_eq!(snap.status, SnapshotStatus::Committed, "{snap:?}");
        let from_manifest = SpawnSource::Manifest {
            manifest: snap.manifest,
            spec: BlobId::ZERO,
        };

        let mut seq = 1u64;
        let mut measure = |cp: &mut ControlPlane, source: SpawnSource| -> Duration {
            let job = JobId::new(9, seq);
            let mut request = [0u8; 16];
            request[..8].copy_from_slice(&seq.to_le_bytes());
            seq += 1;
            let mut it = item(0, job, e1, source, SpawnMode::Clone);
            it.request_id = request;
            let start = Instant::now();
            cp.spawn(lease, vec![it], 3);
            let outcome = cp.ready(job, e1);
            let elapsed = start.elapsed();
            assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");
            cp.terminate(job, e1);
            cp.exit_of(job, e1);
            elapsed
        };

        println!(
            "spawn-to-Ready through rvisor-worker, spinloop guest, {iters} spawns per kind per trial"
        );
        for trial in 1..=trials {
            let mut cold_lat = Vec::new();
            let mut clone_lat = Vec::new();
            for _ in 0..iters {
                cold_lat.push(measure(&mut cp, cold));
                clone_lat.push(measure(&mut cp, from_manifest));
            }
            cold_lat.sort();
            clone_lat.sort();
            println!(
                "trial {trial}: cold_boot p50={:.2} ms p99={:.2} ms | clone p50={:.2} ms p99={:.2} ms",
                percentile_ms(&cold_lat, 50),
                percentile_ms(&cold_lat, 99),
                percentile_ms(&clone_lat, 50),
                percentile_ms(&clone_lat, 99),
            );
        }

        cp.terminate(template, e1);
        cp.exit_of(template, e1);
        drop(cp);
        worker
            .join()
            .expect("worker thread panicked")
            .expect("worker exit");
    }
}

fn main() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    bench::run();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    println!("manifest_spawn_bench: Linux x86_64 only; skipped");
}
