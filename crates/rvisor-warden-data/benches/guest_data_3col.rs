//! Three-column guest data benchmark: native Linux | runsc | rvisor.
//!
//! One static musl guest (`guest/data_guest.rs`) runs Dict put/get round trips one at a time
//! (p50/p99), pipelined Ring append batches and Queue put/get batches against a fresh
//! `rvisor-infra-data` server process per guest run (`DataServer`, in-memory, Unix socket).
//! Native and runsc connect the server's Unix socket; rvisor opens `/run/rvisor/data`, whose
//! `DataFile` forwards to it. Each invocation draws a column order from a seed (printed) and
//! rotates it every trial, so every column runs first once.
//!
//! `cargo bench -p rvisor-warden-data --bench guest_data_3col` (`RUNSC` overrides the `runsc`
//! found on `PATH`).

#![forbid(unsafe_code)]

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "../tests/support/guest_harness.rs"]
mod guest_harness;

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("guest_data_3col requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("__data-server") {
        bench::serve(&args[2]);
        return;
    }
    if args.get(1).map(String::as_str) == Some("__worker-data-server") {
        bench::serve_worker_relay(&args[2]);
        return;
    }
    bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use rvisor_infra_data::{DataServer, DataService, ListenEndpoint};
    use rvisor_kernel_core::Platform;
    use rvisor_warden_data::DATA_FILE_PATH;
    use rvisor_worker_data::{WorkerDataConfig, WorkerDataDaemon};

    use crate::guest_harness::{
        ChildGuard, compile_guest, kvm, ptrace, run_bounded, run_bounded_with, run_rvisor,
        run_rvisor_worker_relay, systrap, temp_dir,
    };

    /// One trial per column, so every column runs first once per invocation.
    const TRIALS: usize = 6;
    const DICT_ITERS: usize = 2000;
    const RING_FRAMES: usize = 2000;
    const RING_BATCH: usize = 64;
    const RING_PIPE: usize = 8;
    const QUEUE_ROUNDS: usize = 1000;
    const QUEUE_BATCH: usize = 64;
    const MSG_BYTES: usize = 64;
    const RUN_TIMEOUT: Duration = Duration::from_secs(180);
    const RUNSC_FLAGS: [&str; 4] = [
        "--rootless",
        "--network=none",
        "--ignore-cgroups",
        "--platform=systrap",
    ];

    const METRICS: &[(&str, &str, &str)] = &[
        ("dict_put", "p50_ns", "Dict put p50 (us)"),
        ("dict_put", "p99_ns", "Dict put p99 (us)"),
        ("dict_get", "p50_ns", "Dict get p50 (us)"),
        ("dict_get", "p99_ns", "Dict get p99 (us)"),
        ("dict_get_loop", "mean_ns", "Dict get mean, no clock (us)"),
        ("ring_append", "msgs_per_s", "Ring append (M msgs/s)"),
        ("ring_append", "mib_per_s", "Ring append (MiB/s)"),
        ("queue_put_get", "msgs_per_s", "Queue put+get (M msgs/s)"),
        ("queue_put_get", "mib_per_s", "Queue put+get (MiB/s)"),
        ("clock", "ns_per_call", "guest clock_gettime (ns)"),
    ];

    /// Server process entry: in-memory `DataService` on a Unix socket; exits when stdin closes.
    pub fn serve(sock: &str) {
        let server = DataServer::bind(
            ListenEndpoint::Unix(PathBuf::from(sock)),
            Arc::new(DataService::in_memory()),
        )
        .expect("bind data server");
        std::thread::spawn(move || {
            let _ = server.serve_forever();
        });
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
        std::process::exit(0);
    }

    /// Worker-local `WorkerDataDaemon` process entry (`rvisor-ring` shared memory); exits on stdin EOF.
    pub fn serve_worker_relay(sock: &str) {
        let daemon =
            WorkerDataDaemon::new(WorkerDataConfig::default()).expect("create worker data daemon");
        let handle = daemon
            .start_unix(PathBuf::from(sock))
            .expect("start worker data daemon");
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
        handle.shutdown();
        std::process::exit(0);
    }

    fn spawn_server(sock: &Path) -> ChildGuard {
        spawn_helper("__data-server", sock)
    }

    fn spawn_worker_relay_server(sock: &Path) -> ChildGuard {
        spawn_helper("__worker-data-server", sock)
    }

    fn spawn_helper(mode: &str, sock: &Path) -> ChildGuard {
        let child = Command::new(std::env::current_exe().expect("current_exe"))
            .arg(mode)
            .arg(sock)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn data server process");
        let guard = ChildGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sock.exists() || UnixStream::connect(sock).is_err() {
            assert!(Instant::now() < deadline, "{mode} server did not come up");
            std::thread::sleep(Duration::from_millis(10));
        }
        guard
    }

    fn runsc_bin() -> PathBuf {
        std::env::var_os("RUNSC").map_or_else(|| PathBuf::from("runsc"), PathBuf::from)
    }

    fn runsc_run(root: &Path, guest: &Path, args: Vec<String>) -> Result<Sample, String> {
        let runsc = runsc_bin();
        let root = format!("--root={}", root.display());
        run_bounded_with(
            Command::new(&runsc)
                .arg(&root)
                .args(RUNSC_FLAGS)
                .args(["--host-uds=open", "do", "-quiet"])
                .arg(guest)
                .args(args),
            RUN_TIMEOUT,
            || runsc_delete_all(&runsc, &root),
        )
        .and_then(|o| parse(&o))
    }

    /// Force-delete every container under this run's own `--root`, sandbox and gofer included.
    fn runsc_delete_all(runsc: &Path, root: &str) {
        let runsc_cmd = || {
            let mut c = Command::new(runsc);
            c.arg(root).args(RUNSC_FLAGS);
            c
        };
        let ids = run_bounded(
            runsc_cmd().args(["list", "-quiet"]),
            Duration::from_secs(10),
        )
        .unwrap_or_default();
        for id in ids.split_whitespace() {
            let _ = run_bounded(
                runsc_cmd().args(["delete", "-force", id]),
                Duration::from_secs(30),
            );
        }
    }

    fn guest_args(transport: &str, path: &str, tag: &str) -> Vec<String> {
        guest_args_with_dict(transport, path, tag, DICT_ITERS)
    }

    fn guest_args_with_dict(
        transport: &str,
        path: &str,
        tag: &str,
        dict_iters: usize,
    ) -> Vec<String> {
        [
            transport.to_string(),
            path.to_string(),
            tag.to_string(),
            dict_iters.to_string(),
            RING_FRAMES.to_string(),
            RING_BATCH.to_string(),
            RING_PIPE.to_string(),
            QUEUE_ROUNDS.to_string(),
            QUEUE_BATCH.to_string(),
            MSG_BYTES.to_string(),
        ]
        .to_vec()
    }

    type Sample = BTreeMap<(String, String), f64>;

    fn parse(out: &str) -> Result<Sample, String> {
        if !out.contains("DATA_GUEST_OK") {
            return Err(format!("guest did not finish:\n{out}"));
        }
        let mut s = Sample::new();
        for line in out.lines() {
            let mut toks = line.split_whitespace();
            let Some(name) = toks.next() else { continue };
            for tok in toks {
                if let Some((k, v)) = tok.split_once('=')
                    && let Ok(v) = v.parse::<f64>()
                {
                    s.insert((name.to_string(), k.to_string()), v);
                }
            }
        }
        Ok(s)
    }

    fn scaled(metric: &str, v: f64) -> f64 {
        match metric {
            "p50_ns" | "p99_ns" | "mean_ns" => v / 1e3,
            "msgs_per_s" => v / 1e6,
            _ => v,
        }
    }

    fn fmt_line(label: &str, trial: usize, s: &Sample) -> String {
        let mut line = format!("  trial {trial} | {label:<34}");
        for (op, metric, title) in METRICS {
            if let Some(v) = s.get(&(op.to_string(), metric.to_string())) {
                line.push_str(&format!(" | {title}={:.3}", scaled(metric, *v)));
            }
        }
        line
    }

    struct Column {
        label: String,
        samples: Vec<Sample>,
        error: Option<String>,
    }

    fn rvisor_run<P: Platform + 'static>(
        platform: Result<Arc<P>, String>,
        elf: &[u8],
        sock: &Path,
        tag: &str,
    ) -> Result<Sample, String> {
        let platform = platform?;
        let mut argv = vec!["/bin/data_guest".to_string()];
        argv.extend(guest_args(
            "file",
            std::str::from_utf8(DATA_FILE_PATH).expect("utf8 path"),
            tag,
        ));
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        parse(&run_rvisor(platform, elf, &argv, sock, RUN_TIMEOUT)?)
    }

    fn rvisor_worker_relay_run<P: Platform + 'static>(
        platform: Result<Arc<P>, String>,
        elf: &[u8],
        relay_sock: &Path,
        job_id: rvisor_protocol::JobId,
        tag: &str,
    ) -> Result<Sample, String> {
        let platform = platform?;
        let mut argv = vec!["/bin/data_guest".to_string()];
        // WorkerRelayDataFile serves Ring and Queue over rvisor-ring shared memory (Dict is regional-only).
        argv.extend(guest_args_with_dict(
            "file",
            std::str::from_utf8(DATA_FILE_PATH).expect("utf8 path"),
            tag,
            0,
        ));
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        parse(&run_rvisor_worker_relay(
            platform,
            elf,
            &argv,
            relay_sock,
            job_id,
            None,
            RUN_TIMEOUT,
        )?)
    }

    pub fn run() {
        let tmp = temp_dir("rvisor-wdata-3col");
        let guest = compile_guest(tmp.path()).expect("build data guest");
        let elf = std::fs::read(&guest).expect("read guest");
        let runsc_version = run_bounded(
            Command::new(runsc_bin()).arg("--version"),
            Duration::from_secs(10),
        )
        .map(|v| v.lines().map(str::trim).collect::<Vec<_>>().join("; "));
        let kvm_tag = if Path::new("/dev/kvm").exists() {
            "nested KVM under WSL2/Hyper-V"
        } else {
            "no /dev/kvm"
        };

        println!("=== Guest data primitives: native Linux | runsc | rvisor ===");
        println!(
            "guest: static musl x86-64 ELF, same binary in every column ({} B)",
            elf.len()
        );
        println!(
            "server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir"
        );
        println!(
            "workload: dict {DICT_ITERS} put+get round trips ({MSG_BYTES} B values, 10% warm-up) | ring {RING_FRAMES} appends x {RING_BATCH} msgs, pipeline {RING_PIPE} | queue {QUEUE_ROUNDS} rounds x {QUEUE_BATCH} msgs (put then get, single_reader auto-ack) | {MSG_BYTES} B msgs"
        );
        println!(
            "transport: native/runsc = guest connects the unix socket; rvisor = guest opens {} (DataFile -> same socket; a blocking read parks the task)",
            String::from_utf8_lossy(DATA_FILE_PATH)
        );
        match &runsc_version {
            Ok(v) => println!("runsc: {} ({v})", runsc_bin().display()),
            Err(e) => println!("runsc: unavailable ({e})"),
        }
        println!("kvm: {kvm_tag}");
        println!("host load average at start: {}", loadavg());
        println!();

        let labels = [
            "native Linux",
            "runsc --platform=systrap",
            "rvisor SeccompTrap",
            "rvisor SeccompTrap (WorkerRelay)",
            "rvisor Ptrace",
            "rvisor KVM (nested)",
        ];
        let mut cols: Vec<Column> = labels
            .iter()
            .map(|l| Column {
                label: (*l).to_string(),
                samples: Vec::new(),
                error: None,
            })
            .collect();

        let n = cols.len();
        let seed = order_seed();
        let base = shuffled(n, seed);
        println!("order seed: {seed} (set GUEST_3COL_SEED to repeat it)");
        for trial in 1..=TRIALS {
            let order: Vec<usize> = (0..n).map(|k| base[(k + trial - 1) % n]).collect();
            println!(
                "trial {trial} order: {}",
                order
                    .iter()
                    .map(|&i| cols[i].label.as_str())
                    .collect::<Vec<_>>()
                    .join(" -> ")
            );
            for i in order {
                let col = &mut cols[i];
                if col.error.is_some() {
                    continue;
                }
                let tag = format!("t{trial}-c{i}");
                let sock = tmp.path().join(format!("{tag}.sock"));
                let sock_str = sock.to_str().expect("utf8 socket path").to_string();
                let (server, res) = if i == 3 {
                    let srv = spawn_worker_relay_server(&sock);
                    let r = rvisor_worker_relay_run(
                        systrap(),
                        &elf,
                        &sock,
                        rvisor_protocol::JobId::new(0, (trial as u64) * 100 + (i as u64)),
                        &tag,
                    );
                    (srv, r)
                } else {
                    let srv = spawn_server(&sock);
                    let r = match i {
                        0 => run_bounded(
                            Command::new(&guest).args(guest_args("unix", &sock_str, &tag)),
                            RUN_TIMEOUT,
                        )
                        .and_then(|o| parse(&o)),
                        1 => match &runsc_version {
                            Ok(_) => runsc_run(
                                &tmp.path().join(format!("runsc-{tag}")),
                                &guest,
                                guest_args("unix", &sock_str, &tag),
                            ),
                            Err(e) => Err(format!("runsc unavailable: {e}")),
                        },
                        2 => rvisor_run(systrap(), &elf, &sock, &tag),
                        4 => rvisor_run(ptrace(), &elf, &sock, &tag),
                        _ => rvisor_run(kvm(), &elf, &sock, &tag),
                    };
                    (srv, r)
                };
                drop(server);
                match res {
                    Ok(s) => {
                        println!("{}", fmt_line(&col.label, trial, &s));
                        col.samples.push(s);
                    }
                    Err(e) => {
                        println!("  trial {trial} | {:<34} | unavailable: {e}", col.label);
                        col.error = Some(e.lines().next().unwrap_or("").to_string());
                    }
                }
            }
            println!();
        }

        println!("=== Summary: median [min-max] over {TRIALS} trials ===");
        let mut header = format!("| {:<26} |", "metric");
        for col in &cols {
            header.push_str(&format!(" {} |", col.label));
        }
        println!("{header}");
        println!("|{}", "---|".repeat(cols.len() + 1));
        for (op, metric, title) in METRICS {
            let mut row = format!("| {title:<26} |");
            for col in &cols {
                let mut v: Vec<f64> = col
                    .samples
                    .iter()
                    .filter_map(|s| s.get(&(op.to_string(), metric.to_string())))
                    .map(|v| scaled(metric, *v))
                    .collect();
                if v.is_empty() {
                    row.push_str(" — |");
                    continue;
                }
                v.sort_by(f64::total_cmp);
                row.push_str(&format!(
                    " {:.3} [{:.3}-{:.3}] |",
                    v[v.len() / 2],
                    v[0],
                    v[v.len() - 1]
                ));
            }
            println!("{row}");
        }
        for col in &cols {
            if let Some(e) = &col.error {
                println!("{}: empty ({e})", col.label);
            }
        }
        println!("host load average at end: {}", loadavg());
    }

    /// `GUEST_3COL_SEED`, or the clock, so each invocation uses a different column order.
    fn order_seed() -> u64 {
        std::env::var("GUEST_3COL_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(1, |d| d.as_nanos() as u64)
            })
    }

    /// `0..n` in an order drawn from `seed` (Fisher-Yates over xorshift64).
    fn shuffled(n: usize, seed: u64) -> Vec<usize> {
        let mut x = seed | 1;
        let mut v: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.swap(i, (x % (i as u64 + 1)) as usize);
        }
        v
    }

    fn loadavg() -> String {
        std::fs::read_to_string("/proc/loadavg")
            .map_or_else(|e| e.to_string(), |s| s.trim().to_string())
    }
}
