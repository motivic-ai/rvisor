use std::fs;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_warden_gpuio::{
    BrokerClient, BrokerConfig, BrokerError, BrokerFd, BrokerServer, DEFAULT_WORKER_COUNT,
    FnExecutor, IOCTL_RING_CAPACITY,
};

const SETUP: Duration = Duration::from_secs(10);
const USAGE: &str = "commit_bench [--rounds N] [--workers W] [--k K,...] [--d-ms MS,...] \
     [--dir DIR] [--raw] [--self-test]";

struct Options {
    rounds: usize,
    workers: usize,
    counts: Vec<usize>,
    delays: Vec<Duration>,
    raw: bool,
    self_test: bool,
    /// Where the broker's socket goes; without it, a fresh temporary directory of the benchmark's.
    dir: Option<PathBuf>,
}

impl Options {
    fn parse() -> Self {
        let mut rounds = 8;
        let mut workers = DEFAULT_WORKER_COUNT;
        let mut counts = Vec::new();
        let mut delays = vec![1, 10, 100];
        let mut raw = false;
        let mut self_test = false;
        let mut dir = None;
        let mut args = std::env::args_os().skip(1);
        while let Some(arg) = args.next() {
            let mut path = || args.next().expect(USAGE);
            let mut value = || path().into_string().expect(USAGE);
            match arg.to_str().expect(USAGE) {
                "--rounds" => rounds = value().parse().expect(USAGE),
                "--workers" => workers = value().parse().expect(USAGE),
                "--k" => {
                    counts = value()
                        .split(',')
                        .map(|s| s.parse().expect(USAGE))
                        .collect()
                }
                "--d-ms" => {
                    delays = value()
                        .split(',')
                        .map(|s| s.parse().expect(USAGE))
                        .collect()
                }
                "--dir" => dir = Some(PathBuf::from(path())),
                "--raw" => raw = true,
                "--self-test" => self_test = true,
                "--help" | "-h" => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                _ => panic!("{USAGE}"),
            }
        }
        if self_test {
            rounds = 1;
            workers = 2;
            counts.clear();
            delays = vec![25];
        }
        assert!(rounds > 0 && (1..=IOCTL_RING_CAPACITY).contains(&workers));
        if counts.is_empty() {
            counts = vec![1, workers, (2 * workers).min(IOCTL_RING_CAPACITY)];
        }
        counts.sort_unstable();
        counts.dedup();
        assert!(
            counts.iter().all(|k| (1..=IOCTL_RING_CAPACITY).contains(k)),
            "K must fit the {IOCTL_RING_CAPACITY} ring slots"
        );
        assert!(delays.iter().all(|ms| (1..=60_000).contains(ms)));
        Self {
            rounds,
            workers,
            counts,
            delays: delays.into_iter().map(Duration::from_millis).collect(),
            raw,
            self_test,
            dir,
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        for n in 0..1024 {
            let name = format!("gpuio-commit-{}-{n}", std::process::id());
            let path = std::env::temp_dir().join(name);
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create benchmark directory: {e}"),
            }
        }
        panic!("could not allocate a fresh benchmark directory");
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy)]
struct Case {
    k: usize,
    delay: Duration,
    timeout: bool,
}

struct Calls {
    entered: mpsc::Receiver<mpsc::Sender<Duration>>,
    finished: mpsc::Receiver<(Instant, Instant)>,
}

struct Sample {
    commit: Duration,
    retry: Option<Duration>,
    remaining: Option<Duration>,
    last_old: Option<Duration>,
}

fn us(d: Duration) -> f64 {
    d.as_secs_f64() * 1e6
}

// The ring waits in a shared FUTEX_WAIT only after it has published the slot.
// Seeing this syscall distinguishes queued work from a submitter that has yet to run.
fn wait_for_submission(task: &Path, deadline: Instant) {
    let syscall = Path::new("/proc").join(task).join("syscall");
    let futex = libc::SYS_futex.to_string();
    loop {
        match fs::read_to_string(&syscall) {
            Ok(line) => {
                let mut fields = line.split_whitespace();
                if fields.next() == Some(futex.as_str())
                    && matches!(fields.nth(1), Some("0x0" | "0"))
                {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("read {} for ring submission: {e}", syscall.display()),
        }
        assert!(Instant::now() < deadline, "ring submission timed out");
        thread::sleep(Duration::from_micros(100));
    }
}

fn round(
    old: &BrokerClient,
    standby: &BrokerClient,
    fd: BrokerFd,
    calls: &Calls,
    case: Case,
    workers: usize,
    number: usize,
) -> Sample {
    let running = workers.min(case.k);
    let mut outcomes = Vec::with_capacity(case.k);
    let submit = |id: usize| {
        let result = old.ioctl(fd, id as u64, 0, 0);
        (Instant::now(), result)
    };
    let (start, reply, result) = thread::scope(|scope| {
        let mut jobs = Vec::with_capacity(case.k);
        for id in 0..running {
            let submit = &submit;
            jobs.push(scope.spawn(move || submit(id)));
        }
        let gates: Vec<_> = (0..running)
            .map(|_| calls.entered.recv_timeout(SETUP).expect("enter executor"))
            .collect();

        let (tasks, queued) = mpsc::channel();
        for id in running..case.k {
            let tasks = tasks.clone();
            let submit = &submit;
            jobs.push(scope.spawn(move || {
                tasks
                    .send(fs::read_link("/proc/thread-self").unwrap())
                    .unwrap();
                submit(id)
            }));
        }
        let deadline = Instant::now() + SETUP;
        for _ in running..case.k {
            let task = queued.recv_timeout(SETUP).expect("start ring submitter");
            wait_for_submission(&task, deadline);
        }
        for gate in gates {
            gate.send(case.delay).expect("release executor");
        }
        let start = Instant::now();
        let result = standby.commit_active();
        let reply = Instant::now();
        for job in jobs {
            outcomes.push(job.join().expect("ioctl thread"));
        }
        (start, reply, result)
    });

    let expected_epoch = old.epoch() + 1;
    let retry = if case.timeout {
        assert_eq!(result, Err(BrokerError::CommitDrainTimeout));
        let retry_start = Instant::now();
        let retry_result = standby.commit_active();
        let latency = retry_start.elapsed();
        assert_eq!(retry_result, Ok(expected_epoch));
        Some(latency)
    } else {
        assert_eq!(result, Ok(expected_epoch));
        None
    };

    let executions: Vec<_> = calls.finished.try_iter().collect();
    assert_eq!(executions.len(), running, "unexpected executor count");
    let remaining = executions
        .iter()
        .map(|&(sleep, finish)| {
            assert!(
                finish >= start,
                "an executor finished before commit; invalid sample"
            );
            if !case.timeout {
                assert!(reply >= finish, "commit returned before executor exit");
                assert!(
                    reply - start + Duration::from_micros(50)
                        >= (sleep + case.delay).saturating_duration_since(start),
                    "commit shorter than remaining sleep"
                );
            }
            finish - start
        })
        .max();
    let mut labels = Vec::new();
    for (id, (_, outcome)) in outcomes.iter().enumerate() {
        if id < running {
            assert_eq!(outcome.as_ref().expect("running ioctl").ret, id as i32);
            labels.push("completed");
        } else {
            assert_eq!(outcome.as_ref().unwrap_err(), &BrokerError::NotActive);
            labels.push("NotActive");
        }
    }
    let last_old = outcomes.iter().map(|(end, _)| *end - start).max();
    let last = last_old.map_or_else(|| "n/a".into(), |d| format!("{:.3}", us(d)));
    println!(
        "round={number} running={running} queued_rejected={} old_by_id=[{}] last_old_us={last}",
        case.k - running,
        labels.join(",")
    );
    Sample {
        commit: reply - start,
        retry,
        remaining,
        last_old,
    }
}

fn distribution(name: &str, d: Duration, samples: impl Iterator<Item = Duration>, raw: bool) {
    let mut samples: Vec<_> = samples.collect();
    if samples.is_empty() {
        println!("{name} count=0");
        return;
    }
    if raw {
        print!("{name} raw_us");
        for &sample in &samples {
            print!(" {:.3}", us(sample));
        }
        println!();
    }
    samples.sort_unstable();
    let n = samples.len();
    let pct = |p: usize| us(samples[(n * p / 100).min(n - 1)]);
    println!(
        "{name} d_ms={} count={n} min_us={:.3} p50_us={:.3} p95_us={:.3} p99_us={:.3} max_us={:.3}",
        d.as_millis(),
        us(samples[0]),
        pct(50),
        pct(95),
        pct(99),
        us(samples[n - 1])
    );
}

fn suite(socket: &Path, options: &Options, cases: &[Case], timeout: Duration) {
    let mut config = BrokerConfig::new(socket);
    config.workers = options.workers;
    config.commit_drain_timeout = timeout;
    let (entered, gates) = mpsc::channel();
    let (finished, exits) = mpsc::channel();
    let calls = Calls {
        entered: gates,
        finished: exits,
    };
    let exec = FnExecutor(move |_: RawFd, id: u64, _: &mut [u8]| {
        let (release, gate) = mpsc::channel::<Duration>();
        entered.send(release).map_err(|_| libc::EPIPE)?;
        let delay = gate.recv_timeout(SETUP).map_err(|_| libc::ETIMEDOUT)?;
        let sleep = Instant::now();
        thread::sleep(delay);
        finished
            .send((sleep, Instant::now()))
            .map_err(|_| libc::EPIPE)?;
        Ok(id as i32)
    });
    let server = BrokerServer::bind_with_executor(config, Arc::new(exec)).expect("bind broker");
    let shutdown = server.shutdown_handle();
    let longest = cases.iter().map(|c| c.delay).max().unwrap();
    thread::scope(|scope| {
        scope.spawn(move || server.run().expect("run broker"));
        let (heartbeat, ticks) = mpsc::channel();
        scope.spawn(move || {
            while ticks.recv_timeout(SETUP + longest + timeout).is_ok() {}
            shutdown.shutdown();
        });
        let mut old = BrokerClient::connect(socket).expect("attach active");
        let fd = old
            .open_device("/dev/null", libc::O_RDONLY)
            .expect("open device");
        for &case in cases {
            let mode = if case.timeout {
                "timeout"
            } else if case.k == 0 {
                "idle"
            } else {
                "loaded"
            };
            println!(
                "# {mode} workers={} k={} d_ms={} drain_timeout_ms={} ioctl_path=ring",
                options.workers,
                case.k,
                case.delay.as_millis(),
                timeout.as_millis()
            );
            let mut samples = Vec::new();
            for number in 1..=options.rounds {
                heartbeat.send(()).expect("round watchdog");
                let standby = BrokerClient::attach_standby(socket).expect("attach standby");
                let sample = round(&old, &standby, fd, &calls, case, options.workers, number);
                if case.timeout {
                    assert!(
                        sample.commit >= timeout,
                        "commit timed out before its bound"
                    );
                }
                old.detach().expect("detach demoted client");
                old = standby;
                samples.push(sample);
            }
            let commit = if case.timeout {
                "commit_CommitDrainTimeout"
            } else {
                "commit_ok"
            };
            distribution(
                commit,
                case.delay,
                samples.iter().map(|s| s.commit),
                options.raw,
            );
            if case.timeout {
                distribution(
                    "retry_ok",
                    Duration::ZERO,
                    samples.iter().filter_map(|s| s.retry),
                    options.raw,
                );
            }
            distribution(
                "executor_remaining",
                case.delay,
                samples.iter().filter_map(|s| s.remaining),
                options.raw,
            );
            distribution(
                "last_old_return",
                case.delay,
                samples.iter().filter_map(|s| s.last_old),
                options.raw,
            );
        }
        old.detach().expect("detach final active");
    });
}

pub fn run() {
    let options = Options::parse();
    let own_dir;
    let dir = match &options.dir {
        Some(dir) => dir.as_path(),
        None => {
            own_dir = TempDir::new();
            &own_dir.0
        }
    };
    let socket = dir.join("broker.sock");
    let mut cases = vec![Case {
        k: 0,
        delay: Duration::ZERO,
        timeout: false,
    }];
    for &k in &options.counts {
        for &delay in &options.delays {
            cases.push(Case {
                k,
                delay,
                timeout: false,
            });
        }
    }
    let longest = *options.delays.iter().max().unwrap();
    let normal_timeout = BrokerConfig::new(&socket).commit_drain_timeout;
    suite(
        &socket,
        &options,
        &cases,
        normal_timeout.max(longest + Duration::from_secs(1)),
    );
    let (delay_ms, timeout_ms) = if options.self_test {
        (300, 25)
    } else {
        (1000, 200)
    };
    let timed_out = Case {
        k: 1,
        delay: Duration::from_millis(delay_ms),
        timeout: true,
    };
    suite(
        &socket,
        &options,
        &[timed_out],
        Duration::from_millis(timeout_ms),
    );
    if options.self_test {
        println!("self-test: PASS");
    }
}
