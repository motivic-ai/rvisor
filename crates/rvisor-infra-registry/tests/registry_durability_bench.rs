#![forbid(unsafe_code)]

//! NVMe durability microbenchmark for `ManifestRegistry` atomic checksummed state-file
//! persistence (`write + sync_all + rename + dir.sync_all`, `docs/roadmap/storage.md`,
//! `#139`, `#229`).
//!
//! Set `RVISOR_NVME_BENCH_DIR` to an absolute path on a local NVMe mount when running on a
//! rented NVMe VM; otherwise defaults to `std::env::temp_dir()`. Every run creates a unique
//! subdirectory keyed by PID and an atomic counter and removes it on drop.
//!
//! Run the release benchmark with:
//! ```text
//! RVISOR_NVME_BENCH_DIR=/mnt/nvme \
//!   cargo test --release -p rvisor-infra-registry --test registry_durability_bench \
//!   -- --ignored --nocapture --test-threads=1
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_infra_registry::{ManifestRegistry, RegistryState, STATE_FILE_NAME, SnapshotEntry};
use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm};

const BENCH_DIR_ENV: &str = "RVISOR_NVME_BENCH_DIR";
const TRIALS: usize = 3;
const WARMUP_OPS: usize = 5;
const COMMIT_OPS_PER_TRIAL: usize = 50;

static BENCH_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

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

#[derive(Clone, Debug)]
struct CommitStats {
    ops: usize,
    state_bytes: u64,
    total: Duration,
    min_us: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    max_us: f64,
    mean_us: f64,
    ops_per_sec: f64,
}

impl CommitStats {
    fn from_samples(samples_ns: &[u64], total: Duration, state_bytes: u64) -> Self {
        assert!(!samples_ns.is_empty(), "samples must be non-empty");
        let mut sorted = samples_ns.to_vec();
        sorted.sort_unstable();
        let len = sorted.len();
        let sum_ns: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
        let secs = total.as_secs_f64().max(1e-9);

        Self {
            ops: len,
            state_bytes,
            total,
            min_us: sorted[0] as f64 / 1_000.0,
            p50_us: percentile_ns(&sorted, 50) as f64 / 1_000.0,
            p95_us: percentile_ns(&sorted, 95) as f64 / 1_000.0,
            p99_us: percentile_ns(&sorted, 99) as f64 / 1_000.0,
            max_us: sorted[len - 1] as f64 / 1_000.0,
            mean_us: (sum_ns as f64 / len as f64) / 1_000.0,
            ops_per_sec: len as f64 / secs,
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

/// Deterministically synthesize a non-zero `BlobClass::Index` `BlobId` from a 64-bit seed.
fn synthetic_manifest_id(seed: u64) -> BlobId {
    let mut digest = [0u8; 32];
    let mut state = seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for chunk in digest.as_chunks_mut::<8>().0 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    digest[0] |= 1;
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        digest,
    )
}

fn state_file_len(dir: &Path) -> u64 {
    fs::metadata(dir.join(STATE_FILE_NAME))
        .expect("stat registry.state")
        .len()
}

/// Seed `existing_snapshots` entries into `trial_dir/registry.state` once, reopen
/// `ManifestRegistry`, and measure `register_snapshot` durable commits at that steady-state size.
fn bench_register_snapshot_trial(
    trial_dir: &Path,
    existing_snapshots: usize,
    warmup_ops: usize,
    ops: usize,
    trial_idx: usize,
) -> CommitStats {
    fs::create_dir_all(trial_dir).expect("create snapshot trial dir");

    // Seed initial state in one atomic save so setup does not spend N fsyncs.
    let mut seed_state = RegistryState::default();
    for i in 0..existing_snapshots {
        let snap_id = format!("seed-snap-{i:06}");
        seed_state.snapshots.insert(
            snap_id.clone(),
            SnapshotEntry {
                snapshot_id: snap_id,
                tenant_id: (i as u64 % 64) + 1,
                manifest: synthetic_manifest_id((i as u64) + 1),
                created_unix_ms: 1_700_000_000_000 + i as u64,
                expires_unix_ms: Some(1_800_000_000_000 + i as u64),
            },
        );
    }
    seed_state
        .save_to_dir(trial_dir)
        .expect("save seeded RegistryState");

    let registry = ManifestRegistry::open(trial_dir).expect("open seeded ManifestRegistry");
    assert_eq!(registry.list_snapshots().len(), existing_snapshots);

    let base_seed = ((trial_idx as u64) << 32) | ((existing_snapshots as u64) << 16);
    for i in 0..warmup_ops {
        registry
            .register_snapshot(SnapshotEntry {
                snapshot_id: "bench-snap-target".to_string(),
                tenant_id: 999,
                manifest: synthetic_manifest_id(base_seed + i as u64),
                created_unix_ms: 1_700_000_100_000 + i as u64,
                expires_unix_ms: Some(1_800_000_100_000 + i as u64),
            })
            .expect("warmup register_snapshot");
    }

    let mut samples_ns = Vec::with_capacity(ops);
    let wall_start = Instant::now();
    for i in 0..ops {
        let entry = SnapshotEntry {
            snapshot_id: "bench-snap-target".to_string(),
            tenant_id: 999,
            manifest: synthetic_manifest_id(base_seed + (warmup_ops + i) as u64),
            created_unix_ms: 1_700_000_200_000 + i as u64,
            expires_unix_ms: Some(1_800_000_200_000 + i as u64),
        };
        let op_start = Instant::now();
        registry
            .register_snapshot(entry)
            .expect("timed register_snapshot");
        let elapsed = op_start.elapsed();
        samples_ns.push(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64);
    }
    let total = wall_start.elapsed();
    let state_bytes = state_file_len(trial_dir);

    drop(registry);
    let _ = fs::remove_dir_all(trial_dir);
    CommitStats::from_samples(&samples_ns, total, state_bytes)
}

/// Measure `ManifestRegistry::register_template` durable commit latency.
fn bench_register_template_trial(
    trial_dir: &Path,
    warmup_ops: usize,
    ops: usize,
    trial_idx: usize,
) -> CommitStats {
    fs::create_dir_all(trial_dir).expect("create register_template trial dir");
    let registry = ManifestRegistry::open(trial_dir).expect("open ManifestRegistry");
    let base_seed = (1u64 << 48) | ((trial_idx as u64) << 32);

    for i in 0..warmup_ops {
        registry
            .register_template(
                format!("warmup-tmpl-{i}"),
                synthetic_manifest_id(base_seed + i as u64),
                1,
            )
            .expect("warmup register_template");
    }

    let mut samples_ns = Vec::with_capacity(ops);
    let wall_start = Instant::now();
    for i in 0..ops {
        let name = format!("bench-tmpl-{i:04}");
        let manifest = synthetic_manifest_id(base_seed + (warmup_ops + i) as u64);
        let op_start = Instant::now();
        registry
            .register_template(name, manifest, 1)
            .expect("timed register_template");
        let elapsed = op_start.elapsed();
        samples_ns.push(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64);
    }
    let total = wall_start.elapsed();
    let state_bytes = state_file_len(trial_dir);

    drop(registry);
    let _ = fs::remove_dir_all(trial_dir);
    CommitStats::from_samples(&samples_ns, total, state_bytes)
}

/// Measure `ManifestRegistry::upgrade_template` durable commit latency (U8 schema-epoch promotion).
fn bench_upgrade_template_trial(
    trial_dir: &Path,
    warmup_ops: usize,
    ops: usize,
    trial_idx: usize,
) -> CommitStats {
    fs::create_dir_all(trial_dir).expect("create upgrade_template trial dir");
    let registry = ManifestRegistry::open(trial_dir).expect("open ManifestRegistry");
    let base_seed = (2u64 << 48) | ((trial_idx as u64) << 32);

    registry
        .register_template("bench-upgrade-tmpl", synthetic_manifest_id(base_seed), 1)
        .expect("initial register_template");

    for i in 0..warmup_ops {
        let epoch = (i + 2) as u32;
        registry
            .upgrade_template(
                "bench-upgrade-tmpl",
                synthetic_manifest_id(base_seed + u64::from(epoch)),
                epoch,
            )
            .expect("warmup upgrade_template");
    }

    let mut samples_ns = Vec::with_capacity(ops);
    let wall_start = Instant::now();
    for i in 0..ops {
        let epoch = (warmup_ops + i + 2) as u32;
        let manifest = synthetic_manifest_id(base_seed + u64::from(epoch));
        let op_start = Instant::now();
        registry
            .upgrade_template("bench-upgrade-tmpl", manifest, epoch)
            .expect("timed upgrade_template");
        let elapsed = op_start.elapsed();
        samples_ns.push(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64);
    }
    let total = wall_start.elapsed();
    let state_bytes = state_file_len(trial_dir);

    drop(registry);
    let _ = fs::remove_dir_all(trial_dir);
    CommitStats::from_samples(&samples_ns, total, state_bytes)
}

fn print_trial_line(case: &str, trial: usize, stats: &CommitStats) {
    println!(
        "RAW case={case} trial={trial} ops={} state_bytes={} p50_us={:.1} p95_us={:.1} p99_us={:.1} mean_us={:.1} min_us={:.1} max_us={:.1} ops_per_sec={:.1} wall_ms={:.2}",
        stats.ops,
        stats.state_bytes,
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

struct SummaryRow {
    label: String,
    trials: Vec<CommitStats>,
}

fn print_summary_table(rows: &[SummaryRow]) {
    println!();
    println!("=== Summary (3-trial median [min..max] spread) ===");
    println!(
        "| {:<42} | {:>11} | {:>16} | {:>16} | {:>16} | {:>12} |",
        "Benchmark", "state_bytes", "p50 (us)", "p95 (us)", "p99 (us)", "ops/sec"
    );
    println!(
        "|{:-<44}|{:-<13}|{:-<18}|{:-<18}|{:-<18}|{:-<14}|",
        "", "", "", "", "", ""
    );
    for row in rows {
        let p50s: Vec<f64> = row.trials.iter().map(|t| t.p50_us).collect();
        let p95s: Vec<f64> = row.trials.iter().map(|t| t.p95_us).collect();
        let p99s: Vec<f64> = row.trials.iter().map(|t| t.p99_us).collect();
        let ops: Vec<f64> = row.trials.iter().map(|t| t.ops_per_sec).collect();
        let state_bytes = row.trials[0].state_bytes;

        let (p50_lo, p50_hi) = min_max_f64(&p50s);
        let (p95_lo, p95_hi) = min_max_f64(&p95s);
        let (p99_lo, p99_hi) = min_max_f64(&p99s);

        println!(
            "| {:<42} | {:>11} | {:>6.1} [{:.0}..{:.0}] | {:>6.1} [{:.0}..{:.0}] | {:>6.1} [{:.0}..{:.0}] | {:>12.1} |",
            row.label,
            state_bytes,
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
        );
    }
}

/// Fast default smoke test exercising all `ManifestRegistry` durability benchmark helpers
/// so default CI prevents bitrot without spending seconds on fsync loops.
#[test]
fn registry_durability_bench_smoke() {
    let dir = BenchDir::new("rvisor-registry-smoke");

    let snap_stats = bench_register_snapshot_trial(&dir.path().join("snap-10"), 10, 1, 3, 0);
    assert_eq!(snap_stats.ops, 3);
    assert!(snap_stats.state_bytes > 0);
    assert!(snap_stats.ops_per_sec > 0.0);

    let reg_tmpl = bench_register_template_trial(&dir.path().join("reg-tmpl"), 1, 3, 0);
    assert_eq!(reg_tmpl.ops, 3);
    assert!(reg_tmpl.state_bytes > 0);

    let upg_tmpl = bench_upgrade_template_trial(&dir.path().join("upg-tmpl"), 1, 3, 0);
    assert_eq!(upg_tmpl.ops, 3);
    assert!(upg_tmpl.state_bytes > 0);
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture --test-threads=1"]
fn registry_durability_bench() {
    let dir = BenchDir::new("rvisor-registry-bench");
    println!("=== rvisor-infra-registry ManifestRegistry Durability Microbench ===");
    println!(
        "CONFIG bench_dir={} source={} trials={} warmup_ops={} commit_ops={}",
        dir.path().display(),
        dir.source,
        TRIALS,
        WARMUP_OPS,
        COMMIT_OPS_PER_TRIAL,
    );
    println!();

    let mut summary = Vec::new();

    // (a) ManifestRegistry::register_snapshot at 10, 100, and 1,000 existing snapshot entries.
    for &existing in &[10usize, 100, 1_000] {
        let case = format!("register_snapshot_existing_{existing}");
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{case}-t{t}"));
            let stats = bench_register_snapshot_trial(
                &trial_dir,
                existing,
                WARMUP_OPS,
                COMMIT_OPS_PER_TRIAL,
                t,
            );
            print_trial_line(&case, t, &stats);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: format!("register_snapshot ({existing} existing)"),
            trials,
        });
    }

    // (b) ManifestRegistry::register_template durable commit latency.
    {
        let case = "register_template";
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{case}-t{t}"));
            let stats =
                bench_register_template_trial(&trial_dir, WARMUP_OPS, COMMIT_OPS_PER_TRIAL, t);
            print_trial_line(case, t, &stats);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: "register_template (durable commit)".to_string(),
            trials,
        });
    }

    // (c) ManifestRegistry::upgrade_template durable commit latency.
    {
        let case = "upgrade_template";
        let mut trials = Vec::with_capacity(TRIALS);
        for t in 1..=TRIALS {
            let trial_dir = dir.path().join(format!("{case}-t{t}"));
            let stats =
                bench_upgrade_template_trial(&trial_dir, WARMUP_OPS, COMMIT_OPS_PER_TRIAL, t);
            print_trial_line(case, t, &stats);
            trials.push(stats);
        }
        summary.push(SummaryRow {
            label: "upgrade_template (U8 epoch commit)".to_string(),
            trials,
        });
    }

    print_summary_table(&summary);
}
