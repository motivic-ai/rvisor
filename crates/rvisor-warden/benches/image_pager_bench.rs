#![forbid(unsafe_code)]

//! Cold start to guest exit of a workload booted from the pinned Ubuntu 24.04 root
//! (`cargo xtask fixtures --ubuntu`) as an `RVIM` image, by where its blobs come from:
//!
//! - `a-local`: `--blob-dir`, a local blob directory (host page cache warm after round 0).
//! - `b-pager-warm`: through a pager whose cache already holds the image.
//! - `c-pager-cold`: through a fresh pager with an empty cache over a `MockS3Server` that
//!   sleeps `RVISOR_BENCH_S3_LATENCY_MS` (default 20) before answering each request.
//! - `d-pager-cold+profile`: as `c`, with the working set recorded from an earlier boot queued
//!   on the pager's prefetch pool (admin `PREFETCH`) just before the warden starts.
//! - `c1m` / `d1m`: `c` and `d` with a 1 MiB fetch unit instead of the default 256 KiB.
//! - `e-runsc`: `runsc do --root <the same tree>`, a locally present root (no remote column).
//!
//! Columns run interleaved (rotated each round), `RVISOR_BENCH_ROUNDS` (default 5) rounds after
//! one unmeasured warm-up round.
//!
//! ```sh
//! cargo xtask fixtures --ubuntu
//! cargo bench -p rvisor-warden --bench image_pager_bench
//! ```

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[path = "../tests/image_pager/mod.rs"]
mod image_pager;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod bench {
    use super::image_pager;

    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use image_pager::{
        ChildGuard, Pager, TempDir, busybox, publish, s3_store, warden_via_dir, warden_via_pager,
    };
    use rvisor_blob::{BlobId, BlobStore, DEFAULT_FETCH_UNIT, LocalDirStore, MockS3Server};
    use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
    use rvisor_protocol::JobId;
    use rvisor_worker_pager::{PagerConfig, file_charge};

    const TIMEOUT: Duration = Duration::from_secs(120);
    const PLATFORM: &str = "systrap";
    const MIB: u64 = 1024 * 1024;
    const BUSYBOX: &str = "/rvisor/busybox";

    #[cfg(target_arch = "x86_64")]
    const LIBS: &str = "/usr/lib/x86_64-linux-gnu/libc.so.6 /usr/lib/x86_64-linux-gnu/libtinfo.so.6 /usr/lib64/ld-linux-x86-64.so.2";
    #[cfg(target_arch = "aarch64")]
    const LIBS: &str = "/usr/lib/aarch64-linux-gnu/libc.so.6 /usr/lib/aarch64-linux-gnu/libtinfo.so.6 /usr/lib/ld-linux-aarch64.so.1";

    /// What `bash -c 'echo hi'` maps (bash, its loader, libc, libtinfo, `ld.so.cache`), read whole
    /// by static busybox, plus a listing of `/etc`.
    fn workload() -> String {
        format!(
            "{BUSYBOX} cat /usr/bin/bash {LIBS} /etc/ld.so.cache > /dev/null && {BUSYBOX} ls /etc > /dev/null && echo hi"
        )
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Col {
        Local,
        Warm,
        Cold { unit: usize, profile: bool },
        Runsc,
    }

    impl Col {
        fn name(self) -> String {
            match self {
                Col::Local => "a-local".into(),
                Col::Warm => "b-pager-warm".into(),
                Col::Cold { unit, profile } => format!(
                    "{}-pager-cold{}{}",
                    if profile { "d" } else { "c" },
                    if profile { "+profile" } else { "" },
                    if unit == DEFAULT_FETCH_UNIT {
                        String::new()
                    } else {
                        format!("@{}KiB", unit / 1024)
                    }
                ),
                Col::Runsc => "e-runsc".into(),
            }
        }
    }

    #[derive(Default)]
    struct Sample {
        ms: f64,
        requests: u64,
        bytes: u64,
        charged: u64,
    }

    struct Bench {
        // Drop `warm` before `s3`, and `s3` before `tmp` (whose drop removes the pager's sockets
        // that `PagerDaemon::shutdown` connects to in order to wake its accept loops).
        warm: Pager,
        s3: MockS3Server,
        tmp: TempDir,
        root: PathBuf,
        local: PathBuf,
        image: BlobId,
        ws: BlobId,
        runsc: Option<PathBuf>,
        uid: u32,
        next_seq: u64,
    }

    fn ubuntu_rootfs() -> Option<PathBuf> {
        let arch = if cfg!(target_arch = "x86_64") {
            "x86_64"
        } else {
            "aarch64"
        };
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(format!("{arch}-linux-gnu/ubuntu-rootfs"));
        if dir.is_dir() {
            Some(dir)
        } else {
            eprintln!(
                "SKIPPED: {} missing; run `cargo xtask fixtures --ubuntu`",
                dir.display()
            );
            None
        }
    }

    fn loadavg() -> String {
        fs::read_to_string("/proc/loadavg")
            .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
            .unwrap_or_else(|_| "unknown".into())
    }

    fn env_u64(name: &str, default: u64) -> u64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    impl Bench {
        fn job(&mut self) -> JobId {
            self.next_seq += 1;
            JobId::new(11, self.next_seq)
        }

        fn pager(&self, name: &str, unit: usize) -> Pager {
            let dir = self.tmp.path().join(name);
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Pager::start(
                &dir,
                Arc::new(s3_store(&self.s3)),
                |cfg: &mut PagerConfig| {
                    cfg.max_cache_bytes = 1024 * MIB;
                    cfg.max_job_bytes = Some(512 * MIB);
                    cfg.fetch_unit_bytes = unit;
                },
            )
        }

        fn argv(&self) -> [String; 4] {
            [BUSYBOX.into(), "sh".into(), "-c".into(), workload()]
        }

        fn run_ok(cmd: Command) -> Duration {
            let start = Instant::now();
            let out = ChildGuard::spawn(cmd).wait_output(TIMEOUT);
            let took = start.elapsed();
            assert!(
                out.status.success() && out.stdout == b"hi\n",
                "status={} stdout={:?} stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            took
        }

        fn boot_via(&self, pager: &Pager, job: JobId) -> Duration {
            let argv = self.argv();
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            Self::run_ok(warden_via_pager(
                Some(PLATFORM),
                &self.image,
                &pager.sock,
                job,
                &argv,
            ))
        }

        fn sample(&mut self, col: Col) -> Option<Sample> {
            let argv = self.argv();
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            match col {
                Col::Local => {
                    let ms = Self::run_ok(warden_via_dir(
                        Some(PLATFORM),
                        &self.image,
                        &self.local,
                        &argv,
                    ));
                    Some(Sample {
                        ms: ms.as_secs_f64() * 1e3,
                        ..Sample::default()
                    })
                }
                Col::Warm => {
                    let job = self.job();
                    self.warm.register(job, Some(self.uid), None);
                    let before = self.s3.request_count();
                    let ms = self.boot_via(&self.warm, job);
                    let requests = self.s3.request_count() - before;
                    self.warm.wait_unpinned(Duration::from_secs(10));
                    let charged = self.warm.daemon.cache().job_charged_bytes(job);
                    self.warm.admin().unregister_sandbox(job).unwrap();
                    Some(Sample {
                        ms: ms.as_secs_f64() * 1e3,
                        requests,
                        bytes: 0,
                        charged,
                    })
                }
                Col::Cold { unit, profile } => {
                    let pager = self.pager("cold", unit);
                    let job = self.job();
                    pager.register(job, Some(self.uid), None);
                    let before = self.s3.request_count();
                    let start = Instant::now();
                    if profile {
                        pager.admin().prefetch_working_set(&self.ws).unwrap();
                    }
                    self.boot_via(&pager, job);
                    let ms = start.elapsed().as_secs_f64() * 1e3;
                    pager.daemon.wait_prefetch_idle();
                    let requests = self.s3.request_count() - before;
                    let bytes = pager.daemon.cache_stats().upstream_bytes_fetched;
                    let charged = pager.daemon.cache().job_charged_bytes(job);
                    drop(pager);
                    let _ = fs::remove_dir_all(self.tmp.path().join("cold"));
                    Some(Sample {
                        ms,
                        requests,
                        bytes,
                        charged,
                    })
                }
                Col::Runsc => {
                    let bin = self.runsc.as_ref()?;
                    let state = self.tmp.path().join("runsc-state");
                    fs::create_dir_all(&state).unwrap();
                    let mut cmd = Command::new(bin);
                    cmd.arg(format!("--root={}", state.display()))
                        .arg(format!("--platform={PLATFORM}"))
                        .args(["--rootless", "--network=none", "--ignore-cgroups", "do"])
                        .arg("--root")
                        .arg(&self.root)
                        .arg("--")
                        .args(argv);
                    let ms = Self::run_ok(cmd);
                    Some(Sample {
                        ms: ms.as_secs_f64() * 1e3,
                        ..Sample::default()
                    })
                }
            }
        }
    }

    fn runsc_bin() -> Option<PathBuf> {
        let out = Command::new("runsc").arg("--version").output().ok()?;
        if !out.status.success() {
            return None;
        }
        let first = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        eprintln!(
            "runsc: {first}, --platform={PLATFORM} --rootless --network=none do --root <tree>"
        );
        Some(PathBuf::from("runsc"))
    }

    fn median(v: &mut [f64]) -> f64 {
        v.sort_by(f64::total_cmp);
        let n = v.len();
        if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        }
    }

    pub fn image_cold_start_by_blob_source() {
        if cfg!(debug_assertions) {
            eprintln!("SKIPPED: run with --release");
            return;
        }
        let (Some(busybox), Some(ubuntu)) = (busybox(), ubuntu_rootfs()) else {
            return;
        };
        let tmp = TempDir::new("bench");
        let root = tmp.path().join("root");
        let status = Command::new("cp")
            .arg("-a")
            .arg(format!("{}/.", ubuntu.display()))
            .arg(&root)
            .status()
            .expect("spawn cp");
        assert!(status.success(), "cp -a ubuntu-rootfs failed");
        fs::create_dir_all(root.join("rvisor")).unwrap();
        fs::copy(&busybox, root.join("rvisor/busybox")).unwrap();

        let local = tmp.path().join("local");
        let store = LocalDirStore::open(&local).unwrap();
        let ingested = ingest_dir(
            &store,
            &root,
            ImageConfig::default(),
            &IngestOptions::default(),
        )
        .unwrap();
        let image = ingested.image_id;
        let s3 = MockS3Server::start_with_bucket(image_pager::BUCKET, false).unwrap();
        let (blobs, bytes) = publish(&store, &s3_store(&s3));
        let whole_image_charge: u64 = store
            .list(None)
            .unwrap()
            .iter()
            .map(|(_, m)| file_charge(m.size, DEFAULT_FETCH_UNIT as u64))
            .sum();
        eprintln!(
            "image: {} files, {blobs} blobs, {:.1} MiB in the store; a job resolving every blob is charged {:.1} MiB at 256 KiB units",
            ingested.stats.file_count,
            bytes as f64 / MIB as f64,
            whole_image_charge as f64 / MIB as f64
        );

        let uid = tmp.uid();
        let latency_ms = env_u64("RVISOR_BENCH_S3_LATENCY_MS", 20);
        let rounds = env_u64("RVISOR_BENCH_ROUNDS", 5) as usize;

        let mut bench = Bench {
            root,
            local,
            image,
            ws: image,
            warm: {
                let dir = tmp.path().join("warm");
                fs::create_dir_all(&dir).unwrap();
                Pager::start(&dir, Arc::new(s3_store(&s3)), |cfg: &mut PagerConfig| {
                    cfg.max_cache_bytes = 1024 * MIB;
                    cfg.max_job_bytes = Some(512 * MIB);
                })
            },
            s3,
            runsc: runsc_bin(),
            tmp,
            uid,
            next_seq: 0,
        };

        let recorder = bench.pager("recorder", DEFAULT_FETCH_UNIT);
        let job = bench.job();
        recorder.register(job, Some(uid), None);
        recorder.admin().start_recording(job).unwrap();
        bench.boot_via(&recorder, job);
        let (ws, ranges) = recorder.admin().save_recording(job).unwrap();
        let recorded = recorder.daemon.cache_stats();
        drop(recorder);
        bench.ws = ws;
        eprintln!(
            "profile: {ranges} ranges; recording boot fetched {} units, {:.2} MiB",
            recorded.upstream_fetches,
            recorded.upstream_bytes_fetched as f64 / MIB as f64
        );
        let warm_job = bench.job();
        bench.warm.register(warm_job, Some(uid), None);
        bench.boot_via(&bench.warm, warm_job);
        bench.s3.set_latency(Duration::from_millis(latency_ms));
        eprintln!("S3 latency injected per request: {latency_ms} ms");

        let cols = [
            Col::Local,
            Col::Warm,
            Col::Cold {
                unit: DEFAULT_FETCH_UNIT,
                profile: false,
            },
            Col::Cold {
                unit: DEFAULT_FETCH_UNIT,
                profile: true,
            },
            Col::Cold {
                unit: 1024 * 1024,
                profile: false,
            },
            Col::Cold {
                unit: 1024 * 1024,
                profile: true,
            },
            Col::Runsc,
        ];
        let mut samples: Vec<Vec<Sample>> = cols.iter().map(|_| Vec::new()).collect();
        for round in 0..=rounds {
            let load_start = loadavg();
            let mut line = Vec::new();
            for k in 0..cols.len() {
                let i = (k + round) % cols.len();
                let Some(s) = bench.sample(cols[i]) else {
                    continue;
                };
                line.push(format!(
                    "{}={:.1}ms/{}req/{:.2}MiB",
                    cols[i].name(),
                    s.ms,
                    s.requests,
                    s.bytes as f64 / MIB as f64
                ));
                if round > 0 {
                    samples[i].push(s);
                }
            }
            eprintln!(
                "round {round}{}: load {load_start} -> {}: {}",
                if round == 0 { " (warm-up)" } else { "" },
                loadavg(),
                line.join(" ")
            );
        }

        println!(
            "\n| column | median ms | min-max ms | S3 requests | MiB from S3 | job charge MiB |\n|---|---|---|---|---|---|"
        );
        for (col, s) in cols.iter().zip(&mut samples) {
            if s.is_empty() {
                println!("| {} | - | - | - | - | - |", col.name());
                continue;
            }
            let mut ms: Vec<f64> = s.iter().map(|x| x.ms).collect();
            let med = median(&mut ms);
            let req: Vec<String> = s.iter().map(|x| x.requests.to_string()).collect();
            let mib = s[0].bytes as f64 / MIB as f64;
            println!(
                "| {} | {med:.1} | {:.1}-{:.1} | {} | {mib:.2} | {:.1} |",
                col.name(),
                ms[0],
                ms[ms.len() - 1],
                req.join(","),
                s[0].charged as f64 / MIB as f64
            );
        }
    }
}

fn main() {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    bench::image_cold_start_by_blob_source();
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    println!("image_pager_bench: Linux x86_64/aarch64 only; skipped");
}
