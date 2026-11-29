#![forbid(unsafe_code)]

//! M4 Demo 4: SIGKILL the real `rvisor-worker-pager` process under running clients, mid-fetch,
//! with the cache at its size budget, and restart it on the same cache directory.
//!
//! The pager fetches from a latency-injected `MockS3Server`. Client threads stand in for
//! sandboxes: each resolves ranges, keeps the returned descriptor of the blob it pins, and
//! reconnects and re-declares its pins after every restart. Checked throughout:
//! - every byte a client reads verifies against the blob id (leaf manifest);
//! - every unit a presence record marks present verifies (checked while the pager is dead);
//! - a held descriptor is never unlinked and always names the one cache file of its blob;
//! - once settled, accounted bytes, on-disk blocks and file counts stay within the budget;
//! - a call in flight when the pager dies fails promptly, and the client recovers.
//!
//! `DEMO4_SEED` and `DEMO4_KILLS` override the random seed and kill count.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, BlobId, BlobStore, LeafManifest, MockS3Server, S3Config, S3Store};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    CacheStats, PagerAdminClient, PagerBlobStore, PagerClient, PresenceRecord, format_blob_filename,
};

const BLOB_LEN: usize = 512 * 1024;
const BLOBS: usize = 24;
const UNIT: usize = 64 * 1024;
const BUDGET: u64 = 3 * 1024 * 1024;
// Clients cycle through every blob, unpinning and closing as they go: far more distinct files
// over a life than the default lifetime bound (the budget) allows, and not what this demo tests.
const JOB_BOUND: u64 = u64::MAX;
const CLIENTS: usize = 4;
const DEFAULT_KILLS: usize = 30;
const LATENCY: Duration = Duration::from_millis(10);
const MAX_FAILURE_LATENCY: Duration = Duration::from_secs(2);
const BLOCK_SLACK: u64 = 4096;
const BUCKET: &str = "demo4";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvpg-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl ChildGuard {
    fn kill(mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

struct Blob {
    id: BlobId,
    manifest: LeafManifest,
}

struct Env {
    cache_dir: PathBuf,
    sock: PathBuf,
    admin_sock: PathBuf,
    s3_endpoint: String,
    blobs: Vec<Blob>,
    by_id: HashMap<BlobId, usize>,
}

impl Env {
    fn blob_path(&self, b: usize) -> PathBuf {
        self.cache_dir
            .join("blobs")
            .join(format_blob_filename(&self.blobs[b].id).unwrap())
    }
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    pause: AtomicBool,
    parked: AtomicUsize,
    alive: AtomicBool,
    generation: AtomicU64,
    deaths_ms: Mutex<HashMap<u64, u64>>,
    failures: Mutex<Vec<(u64, u64, String)>>,
    resolves: AtomicU64,
    failed_calls: AtomicU64,
    inflight_failures: AtomicU64,
    per_client_ok: [AtomicU64; CLIENTS],
    violations: Mutex<Vec<String>>,
}

impl Shared {
    fn violation(&self, msg: String) {
        self.violations.lock().unwrap().push(msg);
    }

    /// SIGKILL and reap the pager, opening a new generation. A process in uninterruptible I/O
    /// dies only when that I/O ends, so its death is timed at the reap, not at the signal.
    fn kill(&self, pager: ChildGuard) {
        self.alive.store(false, Ordering::Release);
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        pager.kill();
        self.deaths_ms
            .lock()
            .unwrap()
            .insert(generation, epoch_ms());
    }

    /// Every failed call must return promptly after the first pager death following its start.
    fn check_failure_latency(&self) {
        let deaths = self.deaths_ms.lock().unwrap();
        for (generation, failed_ms, msg) in self.failures.lock().unwrap().iter() {
            if let Some(died) = deaths.get(&(generation + 1)) {
                let took = Duration::from_millis(failed_ms.saturating_sub(*died));
                if took > MAX_FAILURE_LATENCY {
                    self.violation(format!("{msg}: failed {took:?} after the pager died"));
                }
            }
        }
    }
}

struct Held {
    blob: usize,
    file: File,
    ranges: Vec<(u64, u64)>,
}

fn job(idx: usize) -> JobId {
    JobId::new(4, 100 + idx as u64)
}

fn spawn_pager(env: &Env) -> (ChildGuard, BufReader<std::process::ChildStdout>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor-worker-pager"))
        .args([
            "--cache-dir",
            env.cache_dir.to_str().unwrap(),
            "--socket",
            env.sock.to_str().unwrap(),
            "--admin-socket",
            env.admin_sock.to_str().unwrap(),
            "--s3-endpoint",
            &env.s3_endpoint,
            "--s3-bucket",
            BUCKET,
            "--s3-access-key",
            "ak",
            "--s3-secret-key",
            "sk",
            "--max-cache-bytes",
            &BUDGET.to_string(),
            "--max-job-bytes",
            &JOB_BOUND.to_string(),
            "--fetch-unit-bytes",
            &UNIT.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker-pager");
    let stdout = BufReader::new(child.stdout.take().unwrap());
    (ChildGuard(child), stdout)
}

/// Start the pager, wait for readiness, and register every client job (the worker's role).
fn start_pager(env: &Env) -> (ChildGuard, PagerAdminClient, Duration) {
    let t0 = Instant::now();
    let (child, mut stdout) = spawn_pager(env);
    let mut line = String::new();
    stdout.read_line(&mut line).expect("read listening line");
    assert!(
        line.starts_with("listening="),
        "pager did not become ready: {line:?}"
    );
    let ready = t0.elapsed();
    let mut admin = PagerAdminClient::connect(&env.admin_sock).expect("connect admin");
    for idx in 0..CLIENTS {
        admin
            .register_sandbox(job(idx), 1, PlacementEpoch(1), &[])
            .expect("register sandbox");
    }
    (child, admin, ready)
}

fn verify_present(env: &Env, b: usize, file: &File, offset: u64, len: u64) -> Result<(), String> {
    let mut buf = vec![0u8; len as usize];
    file.read_exact_at(&mut buf, offset)
        .map_err(|e| format!("read blob {b} [{offset}, +{len}): {e}"))?;
    env.blobs[b]
        .manifest
        .verify_range(offset, &buf)
        .map_err(|e| format!("blob {b} [{offset}, +{len}) does not verify: {e}"))
}

fn check_held(env: &Env, shared: &Shared, idx: usize, held: &[Held]) {
    for h in held {
        let fd_meta = h.file.metadata().unwrap();
        if fd_meta.nlink() == 0 {
            shared.violation(format!(
                "client {idx}: blob {} was unlinked while its descriptor is held",
                h.blob
            ));
        }
        if let Ok(path_meta) = fs::metadata(env.blob_path(h.blob))
            && path_meta.ino() != fd_meta.ino()
        {
            shared.violation(format!(
                "client {idx}: blob {} is stored twice (held inode {}, cache file inode {})",
                h.blob,
                fd_meta.ino(),
                path_meta.ino()
            ));
        }
    }
}

fn client_loop(idx: usize, seed: u64, env: Arc<Env>, shared: Arc<Shared>) {
    let mut rng = Rng(seed ^ (0x9E37_79B9_7F4A_7C15u64.wrapping_mul(idx as u64 + 1)) | 1);
    let mut client: Option<PagerClient> = None;
    let mut connected = false;
    let mut trusted_generation = None;
    let mut held: Vec<Held> = Vec::new();

    while !shared.stop.load(Ordering::Acquire) {
        if !connected {
            let generation = shared.generation.load(Ordering::Acquire);
            let was_alive = shared.alive.load(Ordering::Acquire);
            let res = match client.as_mut() {
                None => PagerClient::connect_unix(job(idx), &env.sock).map(|c| {
                    client = Some(c.with_timeout(Some(Duration::from_secs(10))));
                }),
                Some(c) => c.reconnect_and_redeclare(),
            };
            connected = res.is_ok();
            // A session opened while no pager was known alive may belong to one about to die.
            trusted_generation = (was_alive
                && shared.alive.load(Ordering::Acquire)
                && shared.generation.load(Ordering::Acquire) == generation)
                .then_some(generation);
            if !connected {
                thread::sleep(Duration::from_millis(2));
            }
            continue;
        }
        let c = client.as_mut().unwrap();

        if held.len() > 1 {
            let old = held[0].blob;
            match c.unpin_blob(env.blobs[old].id) {
                Ok(()) => drop(held.remove(0)),
                Err(_) => connected = false,
            }
            continue;
        }

        if shared.pause.load(Ordering::Acquire) {
            shared.parked.fetch_add(1, Ordering::AcqRel);
            while shared.pause.load(Ordering::Acquire) && !shared.stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
            shared.parked.fetch_sub(1, Ordering::AcqRel);
            continue;
        }

        let b = match held.last() {
            Some(h) if rng.below(2) == 0 => h.blob,
            _ => rng.below(BLOBS as u64) as usize,
        };
        let offset = rng.below(BLOB_LEN as u64);
        let len = 1 + rng.below((BLOB_LEN as u64 - offset).min(128 * 1024));

        let generation = shared.generation.load(Ordering::Acquire);
        let was_alive =
            shared.alive.load(Ordering::Acquire) && trusted_generation == Some(generation);
        let resolved = match c.resolve_blob(env.blobs[b].id, offset, len) {
            Ok(r) => r,
            Err(err) => {
                shared.failed_calls.fetch_add(1, Ordering::Relaxed);
                shared.failures.lock().unwrap().push((
                    generation,
                    epoch_ms(),
                    format!("client {idx}: {err}"),
                ));
                let still_alive = shared.alive.load(Ordering::Acquire)
                    && shared.generation.load(Ordering::Acquire) == generation;
                if was_alive && still_alive {
                    shared.violation(format!("client {idx}: error while pager alive: {err}"));
                } else if was_alive {
                    shared.inflight_failures.fetch_add(1, Ordering::Relaxed);
                }
                connected = false;
                continue;
            }
        };

        let (po, pl) = (resolved.present_offset, resolved.present_len);
        if resolved.total_len != BLOB_LEN as u64
            || po > offset
            || po + pl < offset + len
            || !po.is_multiple_of(UNIT as u64)
        {
            shared.violation(format!(
                "client {idx}: bad span for blob {b} [{offset}, +{len}): [{po}, +{pl}) of {}",
                resolved.total_len
            ));
        }
        if let Err(msg) = verify_present(&env, b, &resolved.file, po, pl) {
            shared.violation(format!("client {idx}: {msg}"));
        }

        match held.iter().position(|h| h.blob == b) {
            Some(i) => {
                let mut h = held.remove(i);
                let (a, n) = (
                    h.file.metadata().unwrap().ino(),
                    resolved.file.metadata().unwrap().ino(),
                );
                if a != n {
                    shared.violation(format!(
                        "client {idx}: blob {b} resolved to inode {n} while inode {a} is held"
                    ));
                }
                h.ranges.push((po, pl));
                held.push(h);
            }
            None => held.push(Held {
                blob: b,
                file: resolved.file,
                ranges: vec![(po, pl)],
            }),
        }

        // Re-read an earlier range through a descriptor that may predate several restarts.
        let h = &held[rng.below(held.len() as u64) as usize];
        let (ro, rl) = h.ranges[rng.below(h.ranges.len() as u64) as usize];
        if let Err(msg) = verify_present(&env, h.blob, &h.file, ro, rl) {
            shared.violation(format!("client {idx}: held descriptor: {msg}"));
        }
        check_held(&env, &shared, idx, &held);

        shared.resolves.fetch_add(1, Ordering::Relaxed);
        shared.per_client_ok[idx].fetch_add(1, Ordering::Relaxed);
    }
}

/// With the pager dead: every unit a presence record marks present must verify.
fn check_presence_offline(env: &Env) -> Result<u64, String> {
    let mut present_units = 0u64;
    for entry in fs::read_dir(env.cache_dir.join("presence")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "pres") {
            continue;
        }
        let rec = PresenceRecord::decode(&fs::read(&path).unwrap())
            .map_err(|e| format!("{}: undecodable presence record: {e}", path.display()))?;
        let b = *env
            .by_id
            .get(&rec.blob_id)
            .ok_or_else(|| format!("presence record for unknown blob {:?}", rec.blob_id))?;
        let units = (rec.total_len as usize).div_ceil(UNIT) as u32;
        let file = match File::open(env.blob_path(b)) {
            Ok(f) => f,
            Err(_) if rec.present_unit_count() == 0 => continue,
            Err(e) => return Err(format!("blob {b}: presence record but no cache file: {e}")),
        };
        for u in (0..units).filter(|&u| rec.is_present(u)) {
            let (off, len) = rec.unit_byte_range(u).unwrap();
            verify_present(env, b, &file, off, len as u64)
                .map_err(|m| format!("torn unit {u} marked present: {m}"))?;
            present_units += 1;
        }
    }
    Ok(present_units)
}

fn dir_files(dir: &Path) -> Vec<(String, fs::Metadata)> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().unwrap(),
            )
        })
        .collect()
}

/// With clients parked: the pager's accounting and the cache directory agree and fit the budget.
fn check_settled(env: &Env, stats: &CacheStats) -> Result<(), String> {
    let blobs = dir_files(&env.cache_dir.join("blobs"));
    let presence = dir_files(&env.cache_dir.join("presence"));
    let manifests = dir_files(&env.cache_dir.join("manifests"));
    for (name, _) in blobs.iter().chain(&presence).chain(&manifests) {
        if name.starts_with(".tmp-") {
            return Err(format!("leftover staging file {name}"));
        }
    }
    let disk: u64 = blobs.iter().map(|(_, m)| m.blocks() * 512).sum();
    let slack = BLOCK_SLACK * blobs.len() as u64;
    if stats.accounted_bytes > BUDGET {
        return Err(format!(
            "accounted {} > budget {BUDGET}",
            stats.accounted_bytes
        ));
    }
    if disk > stats.accounted_bytes + slack {
        return Err(format!(
            "on-disk {disk} > accounted {} (+{slack} slack): bytes the pager does not account",
            stats.accounted_bytes
        ));
    }
    if blobs.len() != stats.cached_blobs || presence.len() != stats.cached_blobs {
        return Err(format!(
            "{} blob files, {} presence files, {} cached blobs",
            blobs.len(),
            presence.len(),
            stats.cached_blobs
        ));
    }
    if manifests.len() > stats.cached_blobs {
        return Err(format!(
            "{} manifests for {} cached blobs",
            manifests.len(),
            stats.cached_blobs
        ));
    }
    Ok(())
}

fn settle_and_check(env: &Env, shared: &Shared, admin: &mut PagerAdminClient) -> CacheStats {
    shared.pause.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(30);
    while shared.parked.load(Ordering::Acquire) < CLIENTS {
        assert!(Instant::now() < deadline, "clients did not settle");
        thread::sleep(Duration::from_millis(2));
    }
    let stats = admin.cache_stats().expect("STATS");
    if let Err(msg) = check_settled(env, &stats) {
        shared.violation(format!("settled cache: {msg} ({stats:?})"));
    }
    shared.pause.store(false, Ordering::Release);
    stats
}

fn assert_no_violations(shared: &Shared, seed: u64) {
    let v = shared.violations.lock().unwrap();
    assert!(
        v.is_empty(),
        "seed={seed}: {} violations, first: {:#?}",
        v.len(),
        &v[..v.len().min(8)]
    );
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

struct StopGuard {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[test]
fn demo_4_sigkill_real_pager_mid_fetch_under_budget() {
    let seed: u64 = std::env::var("DEMO4_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| epoch_ms().wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let kills: usize = std::env::var("DEMO4_KILLS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_KILLS);
    eprintln!("demo4 seed={seed} kills={kills}");

    let tmp = TempDir::new("demo4");
    let s3 = MockS3Server::start_with_bucket(BUCKET, false).unwrap();
    let store = S3Store::new(S3Config::new(
        s3.endpoint(),
        "us-east-1",
        BUCKET,
        "ak",
        "sk",
    ))
    .unwrap();
    let mut blobs = Vec::new();
    let mut data_rng = Rng(seed);
    for _ in 0..BLOBS {
        let data: Vec<u8> = (0..BLOB_LEN).map(|_| data_rng.next() as u8).collect();
        let (id, manifest) = LeafManifest::compute(BlobClass::Data, &data, UNIT as u32).unwrap();
        store.put(&id, &data).unwrap();
        store.put_leaf_manifest_sidecar(&id, &manifest).unwrap();
        blobs.push(Blob { id, manifest });
    }
    s3.set_latency(LATENCY);

    let env = Arc::new(Env {
        cache_dir: tmp.0.join("cache"),
        sock: tmp.0.join("p.sock"),
        admin_sock: tmp.0.join("a.sock"),
        s3_endpoint: s3.endpoint(),
        by_id: blobs.iter().enumerate().map(|(i, b)| (b.id, i)).collect(),
        blobs,
    });

    let shared = Arc::new(Shared::default());
    let (mut pager, mut admin, _) = start_pager(&env);
    shared.alive.store(true, Ordering::Release);

    let mut guard = StopGuard {
        shared: Arc::clone(&shared),
        threads: Vec::new(),
    };
    for idx in 0..CLIENTS {
        let (env, shared) = (Arc::clone(&env), Arc::clone(&shared));
        guard
            .threads
            .push(thread::spawn(move || client_loop(idx, seed, env, shared)));
    }

    // Warm the cache up to its budget before the first kill.
    let deadline = Instant::now() + Duration::from_secs(60);
    while admin.cache_stats().unwrap().evictions == 0 {
        assert!(Instant::now() < deadline, "cache never reached its budget");
        thread::sleep(Duration::from_millis(20));
    }

    let mut rng = Rng(seed.rotate_left(17) | 1);
    let mut max_evictions = 0;
    let mut recovered_units = 0;
    let mut slowest_ready = Duration::ZERO;
    for i in 0..kills {
        let delay = match rng.below(10) {
            0 | 1 => rng.below(3),
            _ => 5 + rng.below(75),
        };
        thread::sleep(Duration::from_millis(delay));

        shared.kill(pager);
        drop(admin);

        if let Err(msg) = check_presence_offline(&env) {
            shared.violation(format!("after kill {i}: {msg}"));
        }

        // Sometimes kill the next pager again while it is still recovering.
        if rng.below(5) == 0 {
            let (early, _stdout) = spawn_pager(&env);
            thread::sleep(Duration::from_millis(rng.below(4)));
            shared.kill(early);
            if let Err(msg) = check_presence_offline(&env) {
                shared.violation(format!("after early kill {i}: {msg}"));
            }
        }

        let ready;
        (pager, admin, ready) = start_pager(&env);
        slowest_ready = slowest_ready.max(ready);
        shared.alive.store(true, Ordering::Release);
        recovered_units += admin.cache_stats().unwrap().recovered_units;

        if i % 5 == 4 {
            max_evictions =
                max_evictions.max(settle_and_check(&env, &shared, &mut admin).evictions);
        }
        shared.check_failure_latency();
        assert_no_violations(&shared, seed);
    }

    // No more kills: every client must recover and make progress.
    let before: Vec<u64> = shared
        .per_client_ok
        .iter()
        .map(|n| n.load(Ordering::Relaxed))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(30);
    while (0..CLIENTS).any(|c| shared.per_client_ok[c].load(Ordering::Relaxed) < before[c] + 5) {
        assert!(
            Instant::now() < deadline,
            "a client did not recover after the last restart"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let stats = settle_and_check(&env, &shared, &mut admin);
    drop(guard);
    assert_no_violations(&shared, seed);

    eprintln!(
        "demo4: kills={kills} resolves={} failed_calls={} inflight_failures={} \
         recovered_units={recovered_units} max_evictions={max_evictions} \
         slowest_ready={slowest_ready:?} final={stats:?}",
        shared.resolves.load(Ordering::Relaxed),
        shared.failed_calls.load(Ordering::Relaxed),
        shared.inflight_failures.load(Ordering::Relaxed),
    );
    assert!(
        shared.inflight_failures.load(Ordering::Relaxed) > 0,
        "no kill landed while a call was in flight"
    );
    assert!(recovered_units > 0, "no restart recovered a cached unit");
    pager.kill();
}
