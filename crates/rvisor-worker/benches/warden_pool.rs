#![forbid(unsafe_code)]

//! Committed reproducible benchmark comparing:
//! 1. **Fresh warden process spawn** (`Command::spawn` + Unix control-socket bind
//!    + `connect` + `StartColdBoot -> Ready`)
//! 2. **Pre-started idle `WardenPool` acquire** (`WardenPool::try_acquire` +
//!    `StartColdBoot -> Ready`, with process launch & socket bind amortized off
//!    the critical path)
//!
//! Both arms run in the same binary and same run using self-reexec of this
//! optimized binary directly (zero shell wrapper overhead) backed by the real
//! `rvisor_warden_control::WardenControlServer`.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-worker --bench warden_pool
//! ```

use std::env;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, HashAlgorithm, JobId,
    PlacementEpoch, RECORD_VERSION, RuntimeControlMessage, RuntimeStartColdBoot, RuntimeTerminate,
};
use rvisor_warden_control::{ControlCommand, WardenControlServer};
use rvisor_worker::wire::{FrameRead, WardenFrameReader, write_warden_frame};
use rvisor_worker::{WardenPool, WardenPoolConfig};

const WARMUP_ITERS: usize = 5;
const SEQ_ITERS: usize = 40;
const BURST_SIZE: usize = 8;
const BURST_ROUNDS: usize = 5;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp bench dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Some(sock_path) = parse_flag(&args, "--control-socket") {
        run_warden_child(&sock_path);
        return;
    }

    let tmp = TempDir::new("rvisor-bench-warden-pool");
    let blob_dir = tmp.0.join("blobs");
    let fresh_dir = tmp.0.join("fresh");
    let pool_dir = tmp.0.join("pool");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&fresh_dir).unwrap();
    fs::create_dir_all(&pool_dir).unwrap();

    let exe = env::current_exe().expect("current_exe");

    println!("=== rvisor-worker Warden Start Benchmark: Fresh Spawn vs Pre-Started WardenPool ===");
    println!(
        "config: warmup={WARMUP_ITERS} seq_iters={SEQ_ITERS} burst_size={BURST_SIZE} burst_rounds={BURST_ROUNDS}"
    );

    // Warmup both arms so dynamic loader & page cache state are identical.
    for i in 0..WARMUP_ITERS {
        let _ = run_fresh_once(&exe, &fresh_dir, &blob_dir, i as u64 + 1);
    }

    let pool = WardenPool::start(WardenPoolConfig {
        target_size: BURST_SIZE,
        warden_bin: exe.clone(),
        blob_dir: blob_dir.clone(),
        socket_dir: pool_dir.clone(),
        inherit_stdout: false,
        nic_socket: false,
        pager_sock: None,
    })
    .expect("start WardenPool");
    assert!(
        pool.wait_until_ready(BURST_SIZE, Duration::from_secs(10)),
        "pool failed initial warmup"
    );
    for i in 0..WARMUP_ITERS {
        assert!(pool.wait_until_ready(1, Duration::from_secs(5)));
        let _ = run_pooled_once(&pool, i as u64 + 100);
    }
    assert!(
        pool.wait_until_ready(BURST_SIZE, Duration::from_secs(10)),
        "pool failed post-warmup refill"
    );

    // --- Benchmark 1: Sequential spawn -> StartColdBoot -> Ready (N = 40) ---
    let mut fresh_seq_us = Vec::with_capacity(SEQ_ITERS);
    for i in 0..SEQ_ITERS {
        fresh_seq_us.push(run_fresh_once(
            &exe,
            &fresh_dir,
            &blob_dir,
            1_000 + i as u64,
        ));
    }

    let mut pooled_seq_us = Vec::with_capacity(SEQ_ITERS);
    let mut refill_wait_us = Vec::with_capacity(SEQ_ITERS);
    for i in 0..SEQ_ITERS {
        let wait_start = Instant::now();
        assert!(
            pool.wait_until_ready(1, Duration::from_secs(5)),
            "pool replenish timed out"
        );
        refill_wait_us.push(wait_start.elapsed().as_micros() as u64);
        pooled_seq_us.push(run_pooled_once(&pool, 2_000 + i as u64));
    }

    // --- Benchmark 2: Concurrent burst of K = 8 spawns (5 rounds) ---
    let mut fresh_burst_wall_us = Vec::with_capacity(BURST_ROUNDS);
    let mut fresh_burst_item_us = Vec::with_capacity(BURST_ROUNDS * BURST_SIZE);
    for round in 0..BURST_ROUNDS {
        let (wall, items) = run_fresh_burst(&exe, &fresh_dir, &blob_dir, round as u64);
        fresh_burst_wall_us.push(wall);
        fresh_burst_item_us.extend(items);
    }

    let pool = Arc::new(pool);
    let mut pooled_burst_wall_us = Vec::with_capacity(BURST_ROUNDS);
    let mut pooled_burst_item_us = Vec::with_capacity(BURST_ROUNDS * BURST_SIZE);
    for round in 0..BURST_ROUNDS {
        assert!(
            pool.wait_until_ready(BURST_SIZE, Duration::from_secs(10)),
            "pool did not refill to {BURST_SIZE} before burst round {round}"
        );
        let (wall, items) = run_pooled_burst(&pool, round as u64);
        pooled_burst_wall_us.push(wall);
        pooled_burst_item_us.extend(items);
    }

    let (hits, misses, spawned) = pool.stats();
    pool.shutdown();

    let fresh_seq = Stats::compute(&fresh_seq_us);
    let pooled_seq = Stats::compute(&pooled_seq_us);
    let refill_stats = Stats::compute(&refill_wait_us);
    let fresh_burst_wall = Stats::compute(&fresh_burst_wall_us);
    let pooled_burst_wall = Stats::compute(&pooled_burst_wall_us);
    let fresh_burst_item = Stats::compute(&fresh_burst_item_us);
    let pooled_burst_item = Stats::compute(&pooled_burst_item_us);

    println!(
        "seq fresh_spawn_to_ready  (N={SEQ_ITERS}): min={:6} us  p50={:6} us  p95={:6} us  p99={:6} us  max={:6} us  mean={:7.1} us",
        fresh_seq.min, fresh_seq.p50, fresh_seq.p95, fresh_seq.p99, fresh_seq.max, fresh_seq.mean
    );
    println!(
        "seq pooled_acquire_ready  (N={SEQ_ITERS}): min={:6} us  p50={:6} us  p95={:6} us  p99={:6} us  max={:6} us  mean={:7.1} us",
        pooled_seq.min,
        pooled_seq.p50,
        pooled_seq.p95,
        pooled_seq.p99,
        pooled_seq.max,
        pooled_seq.mean
    );
    println!(
        "seq speedup (fresh/pool): p50={:.2}x  p99={:.2}x  mean={:.2}x  (off-path refill wait p50={} us)",
        ratio(fresh_seq.p50, pooled_seq.p50),
        ratio(fresh_seq.p99, pooled_seq.p99),
        fresh_seq.mean / pooled_seq.mean.max(0.1),
        refill_stats.p50,
    );
    println!(
        "burst(K={BURST_SIZE}) fresh_wall   (R={BURST_ROUNDS}): min={:6} us  p50={:6} us  max={:6} us  mean={:7.1} us  (item p50={:6} us, p99={:6} us)",
        fresh_burst_wall.min,
        fresh_burst_wall.p50,
        fresh_burst_wall.max,
        fresh_burst_wall.mean,
        fresh_burst_item.p50,
        fresh_burst_item.p99,
    );
    println!(
        "burst(K={BURST_SIZE}) pooled_wall  (R={BURST_ROUNDS}): min={:6} us  p50={:6} us  max={:6} us  mean={:7.1} us  (item p50={:6} us, p99={:6} us)",
        pooled_burst_wall.min,
        pooled_burst_wall.p50,
        pooled_burst_wall.max,
        pooled_burst_wall.mean,
        pooled_burst_item.p50,
        pooled_burst_item.p99,
    );
    println!(
        "burst(K={BURST_SIZE}) speedup (fresh/pool): wall_p50={:.2}x  item_p50={:.2}x  item_p99={:.2}x",
        ratio(fresh_burst_wall.p50, pooled_burst_wall.p50),
        ratio(fresh_burst_item.p50, pooled_burst_item.p50),
        ratio(fresh_burst_item.p99, pooled_burst_item.p99),
    );
    println!("pool_stats: hits={hits} misses={misses} total_prestarted={spawned}");
}

fn parse_flag(args: &[String], flag: &str) -> Option<String> {
    let mut i = 1;
    while i < args.len() {
        if args[i] == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(val) = args[i].strip_prefix(&format!("{flag}=")) {
            return Some(val.to_owned());
        }
        i += 1;
    }
    None
}

fn run_warden_child(sock_path: &str) {
    let server = WardenControlServer::bind(sock_path).expect("bench warden bind");
    let start = match server.recv_command() {
        Ok(ControlCommand::StartColdBoot(s)) => s,
        _ => return,
    };
    server.notify_ready().expect("bench warden notify_ready");
    if let Ok(Some(ControlCommand::Terminate(_))) =
        server.recv_command_timeout(Duration::from_secs(5))
    {
        let _ = server.notify_exited(ExitRecord {
            record_version: RECORD_VERSION,
            job_id: start.job_id,
            reason: ExitReason::Exited,
            worker_id: start.worker_id,
            epoch: start.epoch,
            attempt: start.attempt,
            exit_code: 0,
            exited_at_unix_ms: 0,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        });
    }
}

/// RAII guard owning a benchmark warden child process, optional connected
/// control socket, and temp files so a panic mid-iteration can never leak
/// child processes or sockets.
struct BenchWardenGuard {
    child: Option<Child>,
    stream: Option<UnixStream>,
    sock_path: PathBuf,
    ej_path: PathBuf,
}

impl BenchWardenGuard {
    fn new(child: Child, sock_path: PathBuf, ej_path: PathBuf) -> Self {
        Self {
            child: Some(child),
            stream: None,
            sock_path,
            ej_path,
        }
    }

    fn with_stream(child: Child, stream: UnixStream, sock_path: PathBuf, ej_path: PathBuf) -> Self {
        Self {
            child: Some(child),
            stream: Some(stream),
            sock_path,
            ej_path,
        }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("bench child already reaped")
    }

    fn set_stream(&mut self, stream: UnixStream) {
        self.stream = Some(stream);
    }

    fn stream_mut(&mut self) -> &mut UnixStream {
        self.stream.as_mut().expect("bench stream not attached")
    }

    fn cleanup(&mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = write_warden_frame(
                &mut stream,
                &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
                2,
            );
            drop(stream);
        }
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_millis(200);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        if !self.sock_path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.sock_path);
        }
        if !self.ej_path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.ej_path);
        }
    }
}

impl Drop for BenchWardenGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn run_fresh_once(exe: &Path, sock_dir: &Path, blob_dir: &Path, seq: u64) -> u64 {
    let sock_path = sock_dir.join(format!("f-{seq:x}.sock"));
    let ej_path = sock_dir.join(format!("f-{seq:x}.exit"));
    let _ = fs::remove_file(&sock_path);

    let start = Instant::now();
    let child = Command::new(exe)
        .arg("--control-socket")
        .arg(&sock_path)
        .arg("--blob-dir")
        .arg(blob_dir)
        .arg("--exit-journal")
        .arg(&ej_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fresh bench warden");
    let mut guard = BenchWardenGuard::new(child, sock_path.clone(), ej_path);

    let stream = connect_with_backoff(&sock_path, guard.child_mut());
    guard.set_stream(stream);
    send_start_and_wait_ready(guard.stream_mut(), seq);
    let elapsed_us = start.elapsed().as_micros() as u64;

    drop(guard);
    elapsed_us
}

fn run_pooled_once(pool: &WardenPool, seq: u64) -> u64 {
    let start = Instant::now();
    let prestarted = pool
        .try_acquire()
        .expect("expected ready prestarted warden");
    let (child, stream, sock_path, ej_path) = prestarted.into_parts();
    let mut guard = BenchWardenGuard::with_stream(child, stream, sock_path, ej_path);
    send_start_and_wait_ready(guard.stream_mut(), seq);
    let elapsed_us = start.elapsed().as_micros() as u64;

    drop(guard);
    elapsed_us
}

fn run_fresh_burst(exe: &Path, sock_dir: &Path, blob_dir: &Path, round: u64) -> (u64, Vec<u64>) {
    let start = Instant::now();
    let mut handles = Vec::with_capacity(BURST_SIZE);
    for idx in 0..BURST_SIZE {
        let exe = exe.to_path_buf();
        let sock_dir = sock_dir.to_path_buf();
        let blob_dir = blob_dir.to_path_buf();
        let seq = 10_000 + round * 100 + idx as u64;
        handles.push(thread::spawn(move || {
            let sock_path = sock_dir.join(format!("fb-{seq:x}.sock"));
            let ej_path = sock_dir.join(format!("fb-{seq:x}.exit"));
            let _ = fs::remove_file(&sock_path);
            let t0 = Instant::now();
            let child = Command::new(&exe)
                .arg("--control-socket")
                .arg(&sock_path)
                .arg("--blob-dir")
                .arg(&blob_dir)
                .arg("--exit-journal")
                .arg(&ej_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn fresh burst warden");
            let mut guard = BenchWardenGuard::new(child, sock_path.clone(), ej_path);
            let stream = connect_with_backoff(&sock_path, guard.child_mut());
            guard.set_stream(stream);
            send_start_and_wait_ready(guard.stream_mut(), seq);
            let item_us = t0.elapsed().as_micros() as u64;
            (item_us, guard)
        }));
    }
    let mut results = Vec::with_capacity(BURST_SIZE);
    for h in handles {
        results.push(h.join().unwrap());
    }
    let wall_us = start.elapsed().as_micros() as u64;
    let mut item_us = Vec::with_capacity(BURST_SIZE);
    for (us, guard) in results {
        item_us.push(us);
        drop(guard);
    }
    (wall_us, item_us)
}

fn run_pooled_burst(pool: &Arc<WardenPool>, round: u64) -> (u64, Vec<u64>) {
    let start = Instant::now();
    let mut handles = Vec::with_capacity(BURST_SIZE);
    for idx in 0..BURST_SIZE {
        let pool = Arc::clone(pool);
        let seq = 20_000 + round * 100 + idx as u64;
        handles.push(thread::spawn(move || {
            let t0 = Instant::now();
            let pre = pool
                .try_acquire()
                .expect("expected prestarted warden in burst");
            let (child, stream, sock_path, ej_path) = pre.into_parts();
            let mut guard = BenchWardenGuard::with_stream(child, stream, sock_path, ej_path);
            send_start_and_wait_ready(guard.stream_mut(), seq);
            let item_us = t0.elapsed().as_micros() as u64;
            (item_us, guard)
        }));
    }
    let mut results = Vec::with_capacity(BURST_SIZE);
    for h in handles {
        results.push(h.join().unwrap());
    }
    let wall_us = start.elapsed().as_micros() as u64;
    let mut item_us = Vec::with_capacity(BURST_SIZE);
    for (us, guard) in results {
        item_us.push(us);
        drop(guard);
    }
    (wall_us, item_us)
}

fn connect_with_backoff(sock_path: &Path, child: &mut Child) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut backoff = Duration::from_micros(100);
    loop {
        match UnixStream::connect(sock_path) {
            Ok(s) => return s,
            Err(e) => {
                if let Ok(Some(st)) = child.try_wait() {
                    panic!("bench warden exited early: {st}");
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out connecting to {}: {e}",
                    sock_path.display()
                );
                thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(2));
            }
        }
    }
}

fn send_start_and_wait_ready(stream: &mut UnixStream, seq: u64) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let start_msg = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
        job_id: JobId::new(1, seq),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob: BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0xAA; 32],
        ),
        lease_deadline_ms: 25_000,
    });
    write_warden_frame(stream, &start_msg, 1).expect("send StartColdBoot");

    let mut reader = WardenFrameReader::new();
    match reader.read_next(stream).expect("read Ready") {
        FrameRead::Frame(_, RuntimeControlMessage::Ready) => {}
        other => panic!("expected Ready, got {other:?}"),
    }
}

struct Stats {
    min: u64,
    p50: u64,
    p95: u64,
    p99: u64,
    max: u64,
    mean: f64,
}

impl Stats {
    fn compute(samples: &[u64]) -> Self {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let sum: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
        Self {
            min: sorted[0],
            p50: sorted[(n * 50) / 100],
            p95: sorted[((n * 95) / 100).min(n - 1)],
            p99: sorted[((n * 99) / 100).min(n - 1)],
            max: sorted[n - 1],
            mean: (sum as f64) / (n as f64),
        }
    }
}

fn ratio(num: u64, den: u64) -> f64 {
    (num as f64) / (den.max(1) as f64)
}
