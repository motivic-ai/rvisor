#![forbid(unsafe_code)]

//! CRC32C on the WAL path: the crate's slice-by-16 tables against the CRC32C instructions of the
//! CPU, and how much of a buffered `RingAppend` batch the checksum is.
//!
//! ```sh
//! cargo bench -p rvisor-infra-data --bench crc32c
//! ```
//!
//! Part 1 times both functions on the same buffers in alternating windows. The instructions are
//! reached through the `crc32c` crate: no safe code can call them (see `BENCHMARKS.md`).
//!
//! Part 2 starts the `rvisor-infra-data` binary with `--durability buffered` and appends
//! `4 KiB, B=1024` batches with `durable=true`, the shape of the comparator's
//! `RingAppend 4 KiB B=1024 WAL buf` row, and reports the server's on-CPU time per batch from
//! `/proc/<pid>/task/*/schedstat` (Linux only; `n/a` elsewhere). Other builds of the server can be measured in the same
//! run, trials alternating, by naming them after `--`:
//!
//! ```sh
//! cargo bench -p rvisor-infra-data --bench crc32c -- stub=/path/to/other/rvisor-infra-data
//! ```

use std::env;
use std::fs;
use std::hint::black_box;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::util::crc32c_update;
use rvisor_infra_data::{CreateOrOpenReq, DataClient, ObjectKind};

const SIZES: [usize; 5] = [64, 1 << 10, 4 << 10, 64 << 10, 4 << 20];
const WINDOW: Duration = Duration::from_millis(100);
const WINDOWS: usize = 5;

const PAYLOAD: usize = 4096;
const BATCH: usize = 1024;
const WARMUP_WAVES: usize = 2;
const WAVES: usize = 64;
const TRIALS: usize = 3;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);

fn gb_per_s(f: impl Fn(u32, &[u8]) -> u32, buf: &[u8]) -> f64 {
    let reps = 1 + (64 << 10) / buf.len();
    let mut calls = 0u64;
    let mut crc = 0u32;
    let t0 = Instant::now();
    while t0.elapsed() < WINDOW {
        for _ in 0..reps {
            crc = f(crc, black_box(buf));
        }
        calls += reps as u64;
    }
    black_box(crc);
    calls as f64 * buf.len() as f64 / t0.elapsed().as_secs_f64() / 1e9
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn random_bytes(len: usize) -> Vec<u8> {
    let mut s = 0x1234_5678_9ABC_DEF0u64;
    (0..len)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        })
        .collect()
}

fn micro() {
    let buf = random_bytes(SIZES[SIZES.len() - 1]);
    println!(
        "--- CRC32C, GB/s (1e9 bytes), median of {WINDOWS} alternating {} ms windows ---",
        WINDOW.as_millis()
    );
    println!("instructions: {}", instructions());
    println!(
        "{:>9}  {:>12}  {:>12}  {:>6}",
        "bytes", "slice-by-16", "crc32c crate", "ratio"
    );
    for len in SIZES {
        let data = &buf[..len];
        assert_eq!(crc32c_update(7, data), crc32c::crc32c_append(7, data));
        let mut soft = Vec::with_capacity(WINDOWS);
        let mut hard = Vec::with_capacity(WINDOWS);
        for _ in 0..WINDOWS {
            soft.push(gb_per_s(crc32c_update, data));
            hard.push(gb_per_s(crc32c::crc32c_append, data));
        }
        let (soft, hard) = (median(soft), median(hard));
        println!(
            "{len:>9}  {soft:>12.2}  {hard:>12.2}  {:>5.1}x",
            hard / soft
        );
    }
}

fn instructions() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        return "x86-64 SSE4.2 crc32";
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        return "arm64 crc32c";
    }
    "none on this CPU: the crate column is its own software fallback"
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = env::temp_dir().join(format!(
            "rvisor-data-crc32c-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server {
    addr: SocketAddr,
    child: Child,
    _tmp: TempDir,
}

impl Server {
    fn spawn(bin: &Path) -> Self {
        let tmp = TempDir::new();
        let addr_file = tmp.0.join("addr.txt");
        let state_dir = tmp.0.join("state");
        fs::create_dir_all(&state_dir).expect("create state dir");
        let child = Command::new(bin)
            .args(["--listen", "127.0.0.1:0", "--durability", "buffered"])
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--state-dir")
            .arg(&state_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-data");
        let mut server = Self {
            addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            child,
            _tmp: tmp,
        };
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Ok(text) = fs::read_to_string(&addr_file)
                && let Ok(addr) = text.trim().parse()
            {
                server.addr = addr;
                return server;
            }
            if let Ok(Some(status)) = server.child.try_wait() {
                panic!("rvisor-infra-data exited before listening: {status}");
            }
            assert!(Instant::now() < deadline, "rvisor-infra-data did not start");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cpu_ns(pid: u32) -> Option<u64> {
    let mut sum = 0;
    for task in fs::read_dir(format!("/proc/{pid}/task")).ok()? {
        let stat = fs::read_to_string(task.ok()?.path().join("schedstat")).ok()?;
        sum += stat.split_whitespace().next()?.parse::<u64>().ok()?;
    }
    Some(sum)
}

fn append_trial(bin: &Path, items: &[Vec<u8>]) -> (f64, f64, Option<f64>) {
    let server = Server::spawn(bin);
    let mut client = DataClient::connect_tcp(server.addr).expect("connect");
    client
        .set_timeouts(Some(SOCKET_TIMEOUT), Some(SOCKET_TIMEOUT))
        .expect("set timeouts");
    let mut req = CreateOrOpenReq::named(ObjectKind::Ring, "bench", "crc32c");
    req.capacity = 65_536;
    req.max_bytes = 512 * 1024 * 1024;
    let ring = client.create_or_open(&req).expect("create ring").object_id;

    for _ in 0..WARMUP_WAVES {
        client
            .ring_append_batch(ring, items, true)
            .expect("warmup append");
    }
    let mut waves_us = Vec::with_capacity(WAVES);
    let pid = server.child.id();
    let cpu0 = cpu_ns(pid);
    let t0 = Instant::now();
    for _ in 0..WAVES {
        let tw = Instant::now();
        client.ring_append_batch(ring, items, true).expect("append");
        waves_us.push(tw.elapsed().as_secs_f64() * 1e6);
    }
    let rate = (WAVES * BATCH) as f64 / t0.elapsed().as_secs_f64();
    let cpu_us = cpu0
        .zip(cpu_ns(pid))
        .map(|(a, b)| (b - a) as f64 / WAVES as f64 / 1e3);
    (rate, median(waves_us), cpu_us)
}

fn wal_row() {
    let mut builds = vec![(
        "this build".to_string(),
        PathBuf::from(env!("CARGO_BIN_EXE_rvisor-infra-data")),
    )];
    for arg in env::args().skip(1) {
        if let Some((label, path)) = arg.split_once('=') {
            builds.push((label.to_string(), PathBuf::from(path)));
        }
    }
    let items: Vec<Vec<u8>> = (0..BATCH).map(|i| vec![i as u8; PAYLOAD]).collect();
    println!(
        "--- RingAppend {PAYLOAD} B, B={BATCH}, durable=true, WAL buffered, 1 client over TCP \
         loopback, {WAVES} waves after {WARMUP_WAVES} warm-up, {TRIALS} trials ---"
    );
    let mut rates = vec![Vec::with_capacity(TRIALS); builds.len()];
    let mut p50s = vec![Vec::with_capacity(TRIALS); builds.len()];
    let mut cpus = vec![Vec::with_capacity(TRIALS); builds.len()];
    for trial in 0..TRIALS {
        for k in 0..builds.len() {
            let i = (trial + k) % builds.len();
            let (label, bin) = &builds[i];
            let (rate, p50_us, cpu_us) = append_trial(bin, &items);
            let cpu = cpu_us.map_or("n/a".to_string(), |us| format!("{us:.1} us"));
            println!(
                "trial {}  {label:<12} {rate:>9.0} msgs/s  batch p50 {p50_us:>7.1} us  \
                 server cpu/batch {cpu}",
                trial + 1
            );
            rates[i].push(rate);
            p50s[i].push(p50_us);
            cpus[i].extend(cpu_us);
        }
    }
    let span = |v: &mut Vec<f64>, digits: usize| {
        v.sort_by(f64::total_cmp);
        match (v.first(), v.last()) {
            (Some(lo), Some(hi)) => format!("{lo:.digits$}-{hi:.digits$}"),
            _ => "n/a".to_string(),
        }
    };
    for (i, (label, _)) in builds.iter().enumerate() {
        println!(
            "{label:<12} {} msgs/s  batch p50 {} us  server cpu/batch {} us (min-max of {TRIALS})",
            span(&mut rates[i], 0),
            span(&mut p50s[i], 1),
            span(&mut cpus[i], 1)
        );
    }

    let record = random_bytes(BATCH * PAYLOAD);
    let us = |gb_per_s: f64| record.len() as f64 / gb_per_s / 1e3;
    println!(
        "checksum of one {} MiB batch: slice-by-16 {:.1} us, crc32c crate {:.1} us",
        record.len() >> 20,
        us(gb_per_s(crc32c_update, &record)),
        us(gb_per_s(crc32c::crc32c_append, &record))
    );
}

fn main() {
    micro();
    wal_row();
}
