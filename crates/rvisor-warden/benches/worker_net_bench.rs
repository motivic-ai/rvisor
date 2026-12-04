#![forbid(unsafe_code)]

//! Create-to-Ready benchmark with and without the worker NIC attach, interleaved.
//!
//! Run with:
//! `RVISOR_STAGE_TRACE=<file> cargo bench -p rvisor-warden --bench worker_net_bench`
//! (without `RVISOR_STAGE_TRACE` the attach-stage line is skipped).

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "../tests/support/manifest_spawn.rs"]
mod support;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use std::fs;
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
    use rvisor_protocol::{
        BlobId, ExitReason, JobId, PlacementEpoch, ReadyOutcome, SpawnMode, SpawnSource,
    };
    use rvisor_worker::NetConfig;

    use super::support::{ControlPlane, TempDir, item, worker_config};

    fn exit_guest_elf() -> &'static [u8] {
        static ELF: OnceLock<Vec<u8>> = OnceLock::new();
        ELF.get_or_init(|| {
            let tmp = TempDir::new("rvisor-worker-net-bench-guest");
            let src = tmp.0.join("exit.rs");
            let bin = tmp.0.join("exit");
            fs::write(&src, "fn main() {}\n").expect("write exit guest");
            let status = Command::new("rustc")
                .args([
                    "--edition=2024",
                    "--target",
                    "x86_64-unknown-linux-musl",
                    "-C",
                    "linker=rust-lld",
                    "-C",
                    "target-feature=+crt-static",
                    "-C",
                    "relocation-model=static",
                    "-O",
                    "-o",
                ])
                .arg(&bin)
                .arg(&src)
                .status()
                .expect("spawn rustc");
            assert!(status.success(), "building exit guest failed");
            fs::read(&bin).expect("read exit guest ELF")
        })
    }

    fn put_exit_spec(blob_dir: &Path) -> BlobId {
        let store = LocalDirStore::open(blob_dir).expect("open blob dir");
        let (image, _) = store.put_data(exit_guest_elf()).expect("store exit guest");
        let (spec, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["exit".into()],
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .expect("store cold boot spec");
        spec
    }

    struct Worker {
        tmp: TempDir,
        cp: Option<ControlPlane>,
        thread: Option<JoinHandle<std::io::Result<()>>>,
    }

    impl Worker {
        fn start(label: &str, net: Option<NetConfig>) -> Self {
            let tmp = TempDir::new(label);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut cfg = worker_config(listener.local_addr().unwrap(), &tmp.0, None);
            cfg.identity = Some(label.into());
            cfg.net = net;
            let thread = thread::spawn(move || rvisor_worker::worker::run(cfg));
            let cp = ControlPlane::accept(&listener, rvisor_protocol::PROTOCOL_VERSION);
            Self {
                tmp,
                cp: Some(cp),
                thread: Some(thread),
            }
        }

        fn blob_dir(&self) -> PathBuf {
            self.tmp.0.join("blobs")
        }

        fn cp(&mut self) -> &mut ControlPlane {
            self.cp.as_mut().unwrap()
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            drop(self.cp.take());
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn create_to_ready(w: &mut Worker, spec: BlobId, job_id: JobId, seq: u64) -> Duration {
        let cp = w.cp();
        let lease = cp.lease_term;
        let epoch = PlacementEpoch(1);
        let mut it = item(
            0,
            job_id,
            epoch,
            SpawnSource::ColdBoot { spec },
            SpawnMode::Clone,
        );
        it.request_id[..8].copy_from_slice(&seq.to_le_bytes());
        let start = Instant::now();
        cp.spawn(lease, vec![it], seq);
        assert!(matches!(
            cp.ready(job_id, epoch),
            ReadyOutcome::Ready { .. }
        ));
        let took = start.elapsed();
        let rec = cp.exit_of(job_id, epoch);
        assert_eq!(
            (rec.reason, rec.exit_code),
            (ExitReason::Exited, 0),
            "bench guest failed: {rec:?}"
        );
        took
    }

    fn percentile_ms(sorted: &[Duration], pct: usize) -> f64 {
        let i = (sorted.len() * pct / 100).min(sorted.len() - 1);
        sorted[i].as_secs_f64() * 1e3
    }

    /// Per-job `nic_attach` -> `nic_attached` from an `RVISOR_STAGE_TRACE` file, in microseconds.
    fn attach_stage_us(trace: &Path, shard: u16) -> Vec<f64> {
        let text = fs::read_to_string(trace).unwrap_or_default();
        let mut start = std::collections::HashMap::new();
        let mut took = Vec::new();
        for line in text.lines() {
            let mut f = line.split(' ');
            let (Some(stage), Some(job), Some(ns)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            if !job.parse::<JobId>().is_ok_and(|id| id.shard == shard) {
                continue;
            }
            let ns: u64 = ns.parse().unwrap_or(0);
            match stage {
                "nic_attach" => {
                    start.insert(job.to_owned(), ns);
                }
                "nic_attached" => {
                    if let Some(s) = start.remove(job) {
                        took.push(ns.saturating_sub(s) as f64 / 1e3);
                    }
                }
                _ => {}
            }
        }
        took.sort_by(f64::total_cmp);
        took
    }

    pub fn run() {
        const N: u64 = 100;
        const TRIALS: u64 = 3;
        let mut plain = Worker::start("rvisor-worker-net-bench-plain", None);
        let mut net = Worker::start("rvisor-worker-net-bench-nic", Some(NetConfig::default()));
        let plain_spec = put_exit_spec(&plain.blob_dir());
        let net_spec = put_exit_spec(&net.blob_dir());
        for trial in 0..TRIALS {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            for i in 0..N {
                let seq = trial * N + i + 1;
                a.push(create_to_ready(
                    &mut plain,
                    plain_spec,
                    JobId::new(9, seq),
                    seq,
                ));
                b.push(create_to_ready(
                    &mut net,
                    net_spec,
                    JobId::new(10, seq),
                    seq,
                ));
            }
            a.sort();
            b.sort();
            for (label, v) in [("no NIC", &a), ("NIC   ", &b)] {
                println!(
                    "trial {trial} {label}: create->Ready p50 {:.2} ms p90 {:.2} ms p99 {:.2} ms (n={N})",
                    percentile_ms(v, 50),
                    percentile_ms(v, 90),
                    percentile_ms(v, 99),
                );
            }
        }
        if let Some(trace) = std::env::var_os("RVISOR_STAGE_TRACE") {
            let us = attach_stage_us(Path::new(&trace), 10);
            if !us.is_empty() {
                let at = |pct: usize| us[(us.len() * pct / 100).min(us.len() - 1)];
                println!(
                    "worker NIC attach stage (connect, send NIC, register): p50 {:.0} us p90 {:.0} us p99 {:.0} us (n={})",
                    at(50),
                    at(90),
                    at(99),
                    us.len()
                );
            }
        }
    }
}

fn main() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    bench::run();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    println!("worker_net_bench: Linux x86_64 only; skipped");
}
