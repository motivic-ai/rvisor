#![forbid(unsafe_code)]

//! Benchmark of held-FD per-job cgroup sampling (`memory.current`,
//! `memory.peak` + per-FD reset, `cpu.stat`), steady-state series append,
//! halving at `SERIES_MAX_POINTS`, computed resident memory per full live
//! attempt, and full-range 720-point reads at 100, 1,000, and 5,000 live
//! attempts.
//!
//! Run with:
//! `cargo bench -p rvisor-worker --bench job_series`

use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_protocol::{Attempt, JobId, PlacementEpoch};
use rvisor_worker::{
    AttemptSeries, CgroupSeriesFds, CgroupSeriesSample, JobSeriesStore, SERIES_EXITED_RETENTION,
    SERIES_MAX_EXITED, SERIES_MAX_POINTS, SERIES_POINT_INTERVAL, SERIES_READ_BUF_LEN, SeriesRead,
    job_cgroup_dir_name,
};

const LIVE_COUNTS: [usize; 3] = [100, 1_000, 5_000];
const APPEND_WARMUP_ROUNDS: usize = 5;
const APPEND_TIMED_ROUNDS: usize = 200;
const READ_WARMUP: usize = 100;
const READ_ITERS: usize = 2_000;
const SINGLE_HALVE_ITERS: usize = 1_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create bench temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "linux")]
fn raise_nofile_soft_limit_to_hard() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let current = getrlimit(Resource::Nofile);
    if current.current == current.maximum {
        return;
    }
    let desired = Rlimit {
        current: current.maximum,
        maximum: current.maximum,
    };
    setrlimit(Resource::Nofile, desired).expect("raise RLIMIT_NOFILE soft limit to hard");
}

#[cfg(not(target_os = "linux"))]
fn raise_nofile_soft_limit_to_hard() {}

fn percentile(sorted: &[Duration], pct: usize) -> Duration {
    let idx = (sorted.len() * pct / 100).min(sorted.len() - 1);
    sorted[idx]
}

fn mean(samples: &[Duration]) -> Duration {
    let total_ns: u128 = samples.iter().map(Duration::as_nanos).sum();
    Duration::from_nanos((total_ns / samples.len() as u128) as u64)
}

fn create_fake_cgroup_dirs(root: &std::path::Path, count: usize) -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(count);
    for i in 0..count {
        let job_id = JobId::new(0, i as u64 + 1);
        let dir = root.join(job_cgroup_dir_name(job_id, 1, PlacementEpoch(1)));
        fs::create_dir(&dir).expect("create fake cgroup dir");
        fs::write(dir.join("memory.current"), "41943040\n").unwrap();
        fs::write(dir.join("memory.peak"), "67108864\n").unwrap();
        fs::write(
            dir.join("cpu.stat"),
            "usage_usec 12345678\nuser_usec 10000000\nsystem_usec 2345678\nnr_periods 100\nnr_throttled 0\nthrottled_usec 0\n",
        )
        .unwrap();
        dirs.push(dir);
    }
    dirs
}

fn make_pre_halve_attempt_series(point_interval: Duration) -> AttemptSeries {
    let interval_ms = u64::try_from(point_interval.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let mut series = AttemptSeries::with_interval(0, point_interval, false);
    for step in 1..SERIES_MAX_POINTS as u64 {
        let sample = CgroupSeriesSample {
            current_memory_bytes: Some(40 * 1024 * 1024 + step * 4096),
            interval_peak_bytes: Some(64 * 1024 * 1024 + step * 4096),
            cpu_usage_usec: Some(step * 500_000),
        };
        series.record_sample(step * interval_ms, &sample);
    }
    assert_eq!(series.columns().len(), SERIES_MAX_POINTS - 1);
    series
}

fn bench_single_halving(point_interval: Duration) -> (Duration, Duration, Duration) {
    let interval_ms = u64::try_from(point_interval.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let template = make_pre_halve_attempt_series(point_interval);
    let trigger_t = SERIES_MAX_POINTS as u64 * interval_ms;
    let trigger_sample = CgroupSeriesSample {
        current_memory_bytes: Some(40 * 1024 * 1024 + SERIES_MAX_POINTS as u64 * 4096),
        interval_peak_bytes: Some(64 * 1024 * 1024 + SERIES_MAX_POINTS as u64 * 4096),
        cpu_usage_usec: Some(SERIES_MAX_POINTS as u64 * 500_000),
    };
    for _ in 0..50 {
        let mut s = template.clone();
        s.record_sample(trigger_t, &trigger_sample);
        debug_assert_eq!(s.columns().len(), SERIES_MAX_POINTS / 2);
        black_box(s.columns().len());
    }
    let mut durations = Vec::with_capacity(SINGLE_HALVE_ITERS);
    for _ in 0..SINGLE_HALVE_ITERS {
        let mut s = template.clone();
        let t0 = Instant::now();
        s.record_sample(trigger_t, &trigger_sample);
        durations.push(t0.elapsed());
        debug_assert_eq!(s.columns().len(), SERIES_MAX_POINTS / 2);
        black_box(s.columns().len());
    }
    durations.sort_unstable();
    (
        percentile(&durations, 50),
        percentile(&durations, 99),
        mean(&durations),
    )
}

fn main() {
    raise_nofile_soft_limit_to_hard();

    let point_interval = std::env::var("RVISOR_SERIES_INTERVAL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(SERIES_POINT_INTERVAL, Duration::from_millis);
    let interval_ms = u64::try_from(point_interval.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);

    println!("=== rvisor-worker JobSeriesStore & held-FD cgroup sampling benchmark ===");
    println!(
        "note: fake cgroup files live in a fresh temp dir (tmpfs or disk, not real cgroupfs); \
         sample-round read times are a lower bound."
    );
    println!(
        "note: resident memory per attempt is computed from container capacities and struct sizes \
         (excluding allocator metadata); each live attempt holds 3 cgroup descriptors."
    );

    let (halve_p50, halve_p99, halve_mean) = bench_single_halving(point_interval);
    println!(
        "single_halve (720 -> 360 points, N={SINGLE_HALVE_ITERS}): p50={:.2} us  p99={:.2} us  mean={:.2} us",
        halve_p50.as_secs_f64() * 1e6,
        halve_p99.as_secs_f64() * 1e6,
        halve_mean.as_secs_f64() * 1e6,
    );

    let tmp = TempDir::new("rvisor-job-series-bench");
    let max_n = *LIVE_COUNTS.iter().max().unwrap();
    let fake_dirs = create_fake_cgroup_dirs(&tmp.0, max_n);

    println!(
        "{:<8} {:>16} {:>16} {:>16} {:>16} {:>18} {:>18}",
        "attempts",
        "sample_p50(ms)",
        "append_p50(us)",
        "halve_all(us)",
        "read719_p50(us)",
        "read719_p99(us)",
        "mem_per_att(B)",
    );

    for &n in &LIVE_COUNTS {
        let clock_ms = Arc::new(AtomicU64::new(0));
        let clock_ref = Arc::clone(&clock_ms);
        let store = JobSeriesStore::with_config(
            true,
            point_interval,
            SERIES_EXITED_RETENTION,
            SERIES_MAX_EXITED,
            Arc::new(move || clock_ref.load(Ordering::Acquire)),
        );

        let mut batch = Vec::with_capacity(n);
        for (i, dir) in fake_dirs[..n].iter().enumerate() {
            let job_id = JobId::new(0, i as u64 + 1);
            let fds = Arc::new(CgroupSeriesFds::open(dir).expect("open fake cgroup fds"));
            assert_eq!(
                fds.open_fd_count(),
                3,
                "expected 3 open descriptors per fake cgroup attempt"
            );
            store.register_live_with_fds(job_id, Attempt(1), PlacementEpoch(1), fds);
            batch.push((
                job_id,
                Attempt(1),
                CgroupSeriesSample {
                    current_memory_bytes: Some(40 * 1024 * 1024),
                    interval_peak_bytes: Some(64 * 1024 * 1024),
                    cpu_usage_usec: Some(0),
                },
            ));
        }

        // 1. Sample round: collect due FDs under one read lock, then read_at(0)
        //    memory.current, memory.peak (+ "1" reset), and cpu.stat into a stack buffer.
        let sample_rounds = if n <= 100 {
            20
        } else if n <= 1_000 {
            10
        } else {
            5
        };
        let mut due_fds = Vec::with_capacity(n);
        let mut samples_buf = Vec::with_capacity(n);
        let mut stack_buf = [0u8; SERIES_READ_BUF_LEN];
        let run_sample_round = |due_fds: &mut Vec<_>,
                                samples_buf: &mut Vec<_>,
                                stack_buf: &mut [u8; SERIES_READ_BUF_LEN]|
         -> usize {
            store.collect_due_fds(interval_ms, due_fds);
            debug_assert_eq!(due_fds.len(), n);
            samples_buf.clear();
            for (job_id, attempt, fds) in due_fds.iter() {
                let s = fds.sample_with_buf(true, stack_buf);
                samples_buf.push((*job_id, *attempt, s));
            }
            due_fds.clear();
            black_box(samples_buf.len())
        };

        for _ in 0..2 {
            assert_eq!(
                run_sample_round(&mut due_fds, &mut samples_buf, &mut stack_buf),
                n
            );
        }
        // Verify every descriptor read produced all three fields cleanly.
        assert!(samples_buf.iter().all(|(_, _, s)| {
            s.current_memory_bytes.is_some()
                && s.interval_peak_bytes.is_some()
                && s.cpu_usage_usec.is_some()
        }));

        let mut sample_durs = Vec::with_capacity(sample_rounds);
        for _ in 0..sample_rounds {
            let t0 = Instant::now();
            black_box(run_sample_round(
                &mut due_fds,
                &mut samples_buf,
                &mut stack_buf,
            ));
            sample_durs.push(t0.elapsed());
        }
        sample_durs.sort_unstable();
        let sample_p50 = percentile(&sample_durs, 50);

        // 2. Populate N live attempts to SERIES_MAX_POINTS - 1 (719) points (capacity = 720).
        for step in 1..SERIES_MAX_POINTS as u64 {
            let t_ms = step * interval_ms;
            clock_ms.store(t_ms, Ordering::Release);
            for (_, _, s) in &mut batch {
                s.cpu_usage_usec = Some(step * 500_000);
            }
            store.record_samples_batch(&batch, t_ms);
        }

        // 3. Computed resident memory per live attempt at full capacity (720 slots).
        let total_live_bytes = store.computed_live_bytes();
        let mem_per_attempt_bytes = total_live_bytes / n;

        // 4. Full-range read of maximum live series (719 points).
        for i in 0..READ_WARMUP {
            let job_id = JobId::new(0, (i % n) as u64 + 1);
            let res = store.read(job_id, Attempt(1), 0, u64::MAX);
            if let SeriesRead::Points { columns, .. } = &res {
                debug_assert_eq!(columns.len(), SERIES_MAX_POINTS - 1);
            }
            black_box(res);
        }
        let mut read_durs = Vec::with_capacity(READ_ITERS);
        for i in 0..READ_ITERS {
            let job_id = JobId::new(0, (i % n) as u64 + 1);
            let t0 = Instant::now();
            let res = store.read(job_id, Attempt(1), 0, u64::MAX);
            read_durs.push(t0.elapsed());
            if let SeriesRead::Points { columns, .. } = &res {
                assert_eq!(columns.len(), SERIES_MAX_POINTS - 1);
            } else {
                panic!("expected full series read");
            }
            black_box(res);
        }
        read_durs.sort_unstable();
        let read_p50 = percentile(&read_durs, 50);
        let read_p99 = percentile(&read_durs, 99);

        // 5. Halving round across all N attempts (719 + 1 = 720 -> halves immediately to 360).
        let mut t_ms = SERIES_MAX_POINTS as u64 * interval_ms;
        clock_ms.store(t_ms, Ordering::Release);
        for (_, _, s) in &mut batch {
            s.cpu_usage_usec = Some(SERIES_MAX_POINTS as u64 * 500_000);
        }
        let halve_round_start = Instant::now();
        store.record_samples_batch(&batch, t_ms);
        let halve_round_dur = halve_round_start.elapsed();

        // 6. Steady-state append round (capacity already 720, len 360..565, zero allocations).
        let doubled_ms = interval_ms.saturating_mul(2);
        let mut step = SERIES_MAX_POINTS as u64 + 1;
        for _ in 0..APPEND_WARMUP_ROUNDS {
            t_ms += doubled_ms;
            clock_ms.store(t_ms, Ordering::Release);
            for (_, _, s) in &mut batch {
                s.cpu_usage_usec = Some(step * 500_000);
            }
            store.record_samples_batch(&batch, t_ms);
            step += 1;
        }
        let mut append_durs = Vec::with_capacity(APPEND_TIMED_ROUNDS);
        for _ in 0..APPEND_TIMED_ROUNDS {
            t_ms += doubled_ms;
            clock_ms.store(t_ms, Ordering::Release);
            for (_, _, s) in &mut batch {
                s.cpu_usage_usec = Some(step * 500_000);
            }
            let t0 = Instant::now();
            store.record_samples_batch(&batch, t_ms);
            append_durs.push(t0.elapsed());
            step += 1;
        }
        append_durs.sort_unstable();
        let append_p50 = percentile(&append_durs, 50);

        println!(
            "{:<8} {:>16.2} {:>16.2} {:>16.2} {:>16.2} {:>18.2} {:>18}",
            n,
            sample_p50.as_secs_f64() * 1e3,
            append_p50.as_secs_f64() * 1e6,
            halve_round_dur.as_secs_f64() * 1e6,
            read_p50.as_secs_f64() * 1e6,
            read_p99.as_secs_f64() * 1e6,
            mem_per_attempt_bytes,
        );
    }
}
