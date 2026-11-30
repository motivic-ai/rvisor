#![forbid(unsafe_code)]

//! NVMe durability microbenchmark for `LocalWalVolumeLog`, `LocalDirStore`, and raw
//! `fsync + rename + dir sync` primitives (`docs/roadmap/storage.md`, `#139`, `#229`).
//!
//! Set `RVISOR_NVME_BENCH_DIR` to an absolute path on a local NVMe mount when running on a
//! rented NVMe VM; otherwise defaults to `std::env::temp_dir()`. Every run creates a unique
//! subdirectory keyed by PID and an atomic counter and removes it on drop.
//!
//! Run the release benchmark with:
//! ```text
//! RVISOR_NVME_BENCH_DIR=/mnt/nvme \
//!   cargo test --release -p rvisor-infra-volume --test nvme_durability_bench \
//!   -- --ignored --nocapture --test-threads=1
//! ```

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore, hash_data};
use rvisor_infra_volume::{LocalWalVolumeLog, VolumeLog};

const BENCH_DIR_ENV: &str = "RVISOR_NVME_BENCH_DIR";
const TRIALS: usize = 3;
const WARMUP_OPS: usize = 10;
const WAL_OPS_PER_TRIAL: usize = 200;
const BLOB_OPS_PER_TRIAL: usize = 100;
const RAW_OPS_PER_TRIAL: usize = 200;

static BENCH_DIR_SEQ: AtomicU64 = AtomicU64::new(0);
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII unique directory under `RVISOR_NVME_BENCH_DIR` (or `std::env::temp_dir()`).
struct BenchDir {
    path: PathBuf,
    source: &'static str,
}

impl BenchDir {
    fn new(prefix: &str) -> Self {
        let (base, source) = match std::env::var_os(BENCH_DIR_ENV) {
            Some(val) if !val.is_empty() => {
                let path = PathBuf::from(val);
                assert!(
                    path.is_absolute(),
                    "{BENCH_DIR_ENV} must be an absolute path, got {}",
                    path.display()
                );
                (path, BENCH_DIR_ENV)
            }
            _ => (std::env::temp_dir(), "temp_dir"),
        };
        let pid = std::process::id();
        let seq = BENCH_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique benchmark directory");
        Self { path, source }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BenchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII cleanup guard for staged temporary files on error or panic.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

#[derive(Clone, Debug)]
struct LatencyStats {
    ops: usize,
    bytes_per_op: usize,
    total: Duration,
    min_us: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    max_us: f64,
    mean_us: f64,
    ops_per_sec: f64,
    mib_per_sec: f64,
}

impl LatencyStats {
    fn from_samples(samples_ns: &[u64], total: Duration, bytes_per_op: usize) -> Self {
        assert!(!samples_ns.is_empty(), "samples must be non-empty");
        let mut sorted = samples_ns.to_vec();
        sorted.sort_unstable();
        let len = sorted.len();
        let sum_ns: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
        let secs = total.as_secs_f64().max(1e-9);
        let ops_per_sec = len as f64 / secs;
        let mib_per_sec = (len * bytes_per_op) as f64 / (1024.0 * 1024.0) / secs;

        Self {
            ops: len,
            bytes_per_op,
            total,
            min_us: sorted[0] as f64 / 1_000.0,
            p50_us: percentile_ns(&sorted, 50) as f64 / 1_000.0,
            p95_us: percentile_ns(&sorted, 95) as f64 / 1_000.0,
            p99_us: percentile_ns(&sorted, 99) as f64 / 1_000.0,
            max_us: sorted[len - 1] as f64 / 1_000.0,
            mean_us: (sum_ns as f64 / len as f64) / 1_000.0,
            ops_per_sec,
            mib_per_sec,
        }
    }
}

fn percentile_ns(sorted: &[u64], pct: usize) -> u64 {
    let idx = (sorted.len() * pct)
        .div_ceil(100)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn median_f64(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    sorted[sorted.len() / 2]
}

fn min_max_f64(values: &[f64]) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for &v in values {
        if v < lo {
            lo = v;
        }
        if v > hi {
            hi = v;
        }
    }
    (lo, hi)
}

fn make_payload(size: usize, seed: u64) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    for (i, byte) in buf.iter_mut().enumerate() {
        *byte = ((i as u64).wrapping_mul(31).wrapping_add(seed) & 0xff) as u8;
    }
    buf
}

fn stamp_counter(buf: &mut [u8], counter: u64) {
    let bytes = counter.to_le_bytes();
    let n = bytes.len().min(buf.len());
    buf[..n].copy_from_slice(&bytes[..n]);
}

fn create_unique_tmp(dir: &Path, tag: &str) -> io::Result<(File, PathBuf, TempFileGuard)> {
    let pid = std::process::id();
    loop {
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(".{tag}-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                let guard = TempFileGuard::new(tmp_path.clone());
                return Ok((file, tmp_path, guard));
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    let dir_file = File::open(dir)?;
    dir_file.sync_all()
}

/// Measure `LocalWalVolumeLog::append` (write + CRC32C + `sync_data`) for a given payload size.
fn bench_wal_append_trial(
    trial_dir: &Path,
    payload_size: usize,
    warmup_ops: usize,
    ops: usize,
    trial_idx: usize,
) -> LatencyStats {
    fs::create_dir_all(trial_dir).expect("create WAL trial dir");
    let wal = LocalWalVolumeLog::open(trial_dir).expect("open LocalWalVolumeLog");
    let mut payload = make_payload(payload_size, (trial_idx as u64) << 32);

    for i in 0..warmup_ops {
        stamp_counter(&mut payload, i as u64);
        wal.append(&payload).expect("warmup WAL append");
    }

    let mut samples_ns = Vec::with_capacity(ops);
    let wall_start = Instant::now();
    for i in 0..ops {
        stamp_counter(&mut payload, (warmup_ops + i) as u64);
        let op_start = Instant::now();
        let idx = wal.append(&payload).expect("timed WAL append");
        let elapsed = op_start.elapsed();
        assert_eq!(idx, (warmup_ops + i + 1) as u64);
        samples_ns.push(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64);
    }
    let total = wall_start.elapsed();

    drop(wal);
    let _ = fs::remove_dir_all(trial_dir);
    LatencyStats::from_samples(&samples_ns, total, payload_size)
}

/// Measure current `LocalDirStore::put_data` (`hash_data + write + flush + rename`, no fsync)
/// vs explicit durable `hash_data + write + sync_data + rename + dir.sync_all` on the same
/// directory in the same run.
fn bench_local_dir_store_trial(
    trial_dir: &Path,
    blob_size: usize,
    warmup_ops: usize,
    ops: usize,
    trial_idx: usize,
) -> (LatencyStats, LatencyStats) {
    fs::create_dir_all(trial_dir).expect("create blob store trial dir");
    let store = LocalDirStore::open(trial_dir).expect("open LocalDirStore");
    let data_dir = store.root().join("d");
    let mut payload = make_payload(blob_size, ((trial_idx as u64) << 32) | 0x1000);

    // Warmup both paths on the same store directory.
    for i in 0..warmup_ops {
        stamp_counter(&mut payload, (i as u64) | (1u64 << 62));
        store.put_data(&payload).expect("warmup LocalDirStore put");
        stamp_counter(&mut payload, (i as u64) | (2u64 << 62));
        durable_put_data(&store, &data_dir, &payload).expect("warmup durable put");
    }

    // 1. Current LocalDirStore::put_data (write + flush + rename, no fsync).
    let mut unsynced_ns = Vec::with_capacity(ops);
    let unsynced_start = Instant::now();
    for i in 0..ops {
        stamp_counter(&mut payload, ((trial_idx as u64) << 40) | (i as u64));
        let op_start = Instant::now();
        let (_id, meta) = store.put_data(&payload).expect("LocalDirStore::put_data");
        let elapsed = op_start.elapsed();
        assert_eq!(meta.size, blob_size as u64);
        unsynced_ns.push(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64);
    }
    let unsynced_total = unsynced_start.elapsed();

    // 2. Explicit durable put_data (hash + write + file.sync_data + rename + dir.sync_all).
    let mut durable_ns = Vec::with_capacity(ops);
    let durable_start = Instant::now();
    for i in 0..ops {
        stamp_counter(
            &mut payload,
            (1u64 << 63) | ((trial_idx as u64) << 40) | (i as u64),
        );
        let op_start = Instant::now();
        durable_put_data(&store, &data_dir, &payload).expect("durable put_data");
        let elapsed = op_start.elapsed();
        durable_ns.push(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64);
    }
    let durable_total = durable_start.elapsed();

    drop(store);
    let _ = fs::remove_dir_all(trial_dir);
    (
        LatencyStats::from_samples(&unsynced_ns, unsynced_total, blob_size),
        LatencyStats::from_samples(&durable_ns, durable_total, blob_size),
    )
}

fn durable_put_data(store: &LocalDirStore, data_dir: &Path, data: &[u8]) -> io::Result<()> {
    let id = hash_data(data);
    let final_path = store
        .blob_path(&id)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let (mut file, tmp_path, mut guard) = create_unique_tmp(data_dir, "durable-blob")?;
    file.write_all(data)?;
    file.sync_data()?;
    drop(file);
    fs::rename(&tmp_path, &final_path)?;
    guard.disarm();
    sync_dir(data_dir)?;
    Ok(())
}

/// Measure raw `write + file.sync_all + rename + dir.sync_all` primitive latency (4 KiB file)
/// as the hardware floor reference.
fn bench_raw_fsync_rename_trial(
    trial_dir: &Path,
    file_size: usize,
    warmup_ops: usize,
    ops: usize,
    trial_idx: usize,
) -> LatencyStats {
    fs::create_dir_all(trial_dir).expect("create raw primitive trial dir");
    let mut payload = make_payload(file_size, ((trial_idx as u64) << 32) | 0x2000);
    let target_path = trial_dir.join("target.bin");

    for i in 0..warmup_ops {
        stamp_counter(&mut payload, i as u64);
        raw_fsync_rename_sync_dir(trial_dir, &target_path, &payload)
            .expect("warmup raw fsync+rename");
    }

    let mut samples_ns = Vec::with_capacity(ops);
    let wall_start = Instant::now();
    for i in 0..ops {
        stamp_counter(&mut payload, (warmup_ops + i) as u64);
        let op_start = Instant::now();
        raw_fsync_rename_sync_dir(trial_dir, &target_path, &payload)
            .expect("timed raw fsync+rename");
        let elapsed = op_start.elapsed();
        samples_ns.push(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64);
    }
    let total = wall_start.elapsed();

    let _ = fs::remove_dir_all(trial_dir);
    LatencyStats::from_samples(&samples_ns, total, file_size)
}

fn raw_fsync_rename_sync_dir(dir: &Path, target_path: &Path, data: &[u8]) -> io::Result<()> {
    let (mut file, tmp_path, mut guard) = create_unique_tmp(dir, "raw-floor")?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, target_path)?;
    guard.disarm();
    sync_dir(dir)?;
    Ok(())
}

fn print_trial_line(case: &str, trial: usize, stats: &LatencyStats, show_mib: bool) {
    if show_mib {
        println!(
            "RAW case={case} trial={trial} ops={} bytes={} p50_us={:.1} p95_us={:.1} p99_us={:.1} mean_us={:.1} min_us={:.1} max_us={:.1} ops_per_sec={:.1} mib_per_sec={:.2} wall_ms={:.2}",
            stats.ops,
            stats.bytes_per_op,
            stats.p50_us,
            stats.p95_us,
            stats.p99_us,
            stats.mean_us,
            stats.min_us,
            stats.max_us,
            stats.ops_per_sec,
            stats.mib_per_sec,
            stats.total.as_secs_f64() * 1_000.0,
        );
    } else {
        println!(
            "RAW case={case} trial={trial} ops={} bytes={} p50_us={:.1} p95_us={:.1} p99_us={:.1} mean_us={:.1} min_us={:.1} max_us={:.1} ops_per_sec={:.1} wall_ms={:.2}",
            stats.ops,
            stats.bytes_per_op,
            stats.p50_us,
            stats.p95_us,
            stats.p99_us,
            stats.mean_us,
            stats.min_us,
            stats.max_us,
            stats.ops_per_sec,
            stats.total.as_secs_f64() * 1_000.0,
        );
    }
}

struct SummaryRow {
    label: String,
    trials: Vec<LatencyStats>,
    show_mib: bool,
}

fn print_summary_table(rows: &[SummaryRow]) {
    println!();
    println!("=== Summary (3-trial median [min..max] spread) ===");
    println!(
        "| {:<42} | {:>16} | {:>16} | {:>16} | {:>14} | {:>12} |",
        "Benchmark", "p50 (us)", "p95 (us)", "p99 (us)", "ops/sec", "MiB/s"
    );
    println!(
        "|{:-<44}|{:-<18}|{:-<18}|{:-<18}|{:-<16}|{:-<14}|",
        "", "", "", "", "", ""
    );
    for row in rows {
        let p50s: Vec<f64> = row.trials.iter().map(|t| t.p50_us).collect();
        let p95s: Vec<f64> = row.trials.iter().map(|t| t.p95_us).collect();
        let p99s: Vec<f64> = row.trials.iter().map(|t| t.p99_us).collect();
        let ops: Vec<f64> = row.trials.iter().map(|t| t.ops_per_sec).collect();
        let mibs: Vec<f64> = row.trials.iter().map(|t| t.mib_per_sec).collect();

        let (p50_lo, p50_hi) = min_max_f64(&p50s);
        let (p95_lo, p95_hi) = min_max_f64(&p95s);
        let (p99_lo, p99_hi) = min_max_f64(&p99s);
        let mib_col = if row.show_mib {
            format!("{:.2}", median_f64(&mibs))
        } else {
            "-".to_string()
        };

        println!(
            "| {:<42} | {:>6.1} [{:.0}..{:.0}] | {:>6.1} [{:.0}..{:.0}] | {:>6.1} [{:.0}..{:.0}] | {:>14.1} | {:>12} |",
            row.label,
            median_f64(&p50s),
            p50_lo,
            p50_hi,
            median_f64(&p95s),
            p95_lo,
            p95_hi,
            median_f64(&p99s),
            p99_lo,
            p99_hi,
            median_f64(&ops),
            mib_col,
        );
    }
}

/// Fast default smoke test exercising all three durability benchmark helpers so default CI
/// prevents bitrot without spending seconds on fsync loops.
#[test]
fn nvme_durability_bench_smoke() {
    let dir = BenchDir::new("rvisor-nvme-smoke");

    let wal_stats = bench_wal_append_trial(&dir.path().join("wal-512"), 512, 1, 3, 0);
    assert_eq!(wal_stats.ops, 3);
    assert!(wal_stats.ops_per_sec > 0.0);

    let (unsynced, durable) =
        bench_local_dir_store_trial(&dir.path().join("blob-4k"), 4096, 1, 3, 0);
    assert_eq!(unsynced.ops, 3);
    assert_eq!(durable.ops, 3);
    assert!(unsynced.mib_per_sec > 0.0);
    assert!(durable.mib_per_sec > 0.0);

    let raw_stats = bench_raw_fsync_rename_trial(&dir.path().join("raw-4k"), 4096, 1, 3, 0);
    assert_eq!(raw_stats.ops, 3);
    assert!(raw_stats.ops_per_sec > 0.0);
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture --test-threads=1"]
fn nvme_durability_bench() {
    let dir = BenchDir::new("rvisor-nvme-bench");
    println!("=== rvisor-infra-volume NVMe Durability Microbench ===");
    println!(
        "CONFIG bench_dir={} source={} trials={} warmup_ops={} wal_ops={} blob_ops={} raw_ops={}",
        dir.path().display(),
        dir.source,
        TRIALS,
        WARMUP_OPS,
        WAL_OPS_PER_TRIAL,
        BLOB_OPS_PER_TRIAL,
        RAW_OPS_PER_TRIAL,
    );
    println!();

    let mut summary = Vec::new();

    // (a) LocalWalVolumeLog::append per-entry sync_data latency (512 B, 4 KiB).
    for &(label, size) in &[("wal_append_512B", 512usize), ("wal_append_4KiB", 4096)] {
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{label}-t{t}"));
            let stats = bench_wal_append_trial(&trial_dir, size, WARMUP_OPS, WAL_OPS_PER_TRIAL, t);
            print_trial_line(label, t, &stats, false);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: format!("LocalWalVolumeLog::append ({size} B)"),
            trials,
            show_mib: false,
        });
    }

    // (b) LocalDirStore::put_data (write + rename) vs explicit durable (write + sync_data + rename + dir.sync_all).
    for &(size_label, size) in &[
        ("4KiB", 4 * 1024usize),
        ("64KiB", 64 * 1024),
        ("256KiB", 256 * 1024),
    ] {
        let mut unsynced_trials = Vec::with_capacity(TRIALS);
        let mut durable_trials = Vec::with_capacity(TRIALS);
        let unsynced_case = format!("local_dir_store_put_{size_label}");
        let durable_case = format!("durable_put_sync_{size_label}");

        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("blob-{size_label}-t{t}"));
            let (unsynced, durable) =
                bench_local_dir_store_trial(&trial_dir, size, WARMUP_OPS, BLOB_OPS_PER_TRIAL, t);
            print_trial_line(&unsynced_case, t, &unsynced, true);
            print_trial_line(&durable_case, t, &durable, true);
            unsynced_trials.push(unsynced);
            durable_trials.push(durable);
        }

        summary.push(SummaryRow {
            label: format!("LocalDirStore::put_data ({size_label}, unsync)"),
            trials: unsynced_trials,
            show_mib: true,
        });
        summary.push(SummaryRow {
            label: format!("Durable put_data ({size_label}, sync+dir)"),
            trials: durable_trials,
            show_mib: true,
        });
    }

    // (c) Raw fsync + rename + parent-dir sync_all hardware floor (4 KiB).
    {
        let label = "raw_fsync_rename_dirsync_4KiB";
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{label}-t{t}"));
            let stats =
                bench_raw_fsync_rename_trial(&trial_dir, 4096, WARMUP_OPS, RAW_OPS_PER_TRIAL, t);
            print_trial_line(label, t, &stats, false);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: "Raw fsync+rename+dir_sync (4 KiB floor)".to_string(),
            trials,
            show_mib: false,
        });
    }

    print_summary_table(&summary);
}
