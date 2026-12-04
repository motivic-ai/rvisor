use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::super::*;
use super::{FakeClock, sample};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn collect_due_fds_respects_point_interval_and_closes_on_exit() {
    let tmp = TempDir::new("rvisor-series-due");
    fs::write(tmp.0.join("memory.current"), "4096\n").unwrap();
    fs::write(tmp.0.join("memory.peak"), "8192\n").unwrap();
    fs::write(tmp.0.join("cpu.stat"), "usage_usec 100\n").unwrap();

    let clock = FakeClock::new(1_000_000);
    let store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );
    let job = JobId::new(1, 15);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(1);
    let fds = Arc::new(CgroupSeriesFds::open(&tmp.0).expect("open fake cgroup fds"));
    let weak_fds = Arc::downgrade(&fds);
    store.register_live_with_fds(job, attempt, epoch, fds);

    let mut due = Vec::new();
    // Not due before 10 s have elapsed.
    store.collect_due_fds(1_009_999, &mut due);
    assert!(due.is_empty());

    // Due at +10 s.
    store.collect_due_fds(1_010_000, &mut due);
    assert_eq!(due.len(), 1);
    due.clear();

    // Recording advances next_sample_ms to +20 s.
    store.record_samples_batch(
        &[(job, attempt, sample(Some(100), Some(4096), Some(8192)))],
        1_010_000,
    );
    store.collect_due_fds(1_019_999, &mut due);
    assert!(due.is_empty());
    store.collect_due_fds(1_020_000, &mut due);
    assert_eq!(due.len(), 1);
    due.clear();

    // Exiting drops the store's Arc<CgroupSeriesFds> immediately.
    assert!(weak_fds.upgrade().is_some());
    store.finish_attempt(job, attempt, epoch, None);
    assert!(weak_fds.upgrade().is_none());
}

#[test]
fn halving_at_bound_doubles_interval_preserves_span_and_monotonic_cpu() {
    let tmp = TempDir::new("rvisor-series-halve");
    fs::write(tmp.0.join("memory.current"), "4096\n").unwrap();
    fs::write(tmp.0.join("memory.peak"), "8192\n").unwrap();
    fs::write(tmp.0.join("cpu.stat"), "usage_usec 100\n").unwrap();

    let clock = FakeClock::new(0);
    let store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );
    let job = JobId::new(2, 1);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(5);
    store.register_live_with_fds(
        job,
        attempt,
        epoch,
        Arc::new(CgroupSeriesFds::open(&tmp.0).expect("open fake cgroup fds")),
    );

    // Fill SERIES_MAX_POINTS - 1 (719) points at 10 s intervals (just before halving).
    for i in 1..SERIES_MAX_POINTS as u64 {
        clock.set(i * 10_000);
        let peak = if i % 2 == 1 { i * 1000 + 500 } else { i * 1000 };
        store.record_sample(
            job,
            attempt,
            &sample(Some(i * 100), Some(i * 1000), Some(peak)),
        );
    }

    let SeriesRead::Points {
        interval_ms: before_interval,
        peaks_sampled: before_sampled,
        columns: before_cols,
        ..
    } = store.read(job, attempt, 0, u64::MAX)
    else {
        panic!("expected points before bound");
    };
    assert_eq!(before_interval, 10_000);
    assert!(!before_sampled);
    assert_eq!(before_cols.len(), SERIES_MAX_POINTS - 1);
    assert_eq!(before_cols.t_unix_ms[0], 10_000);
    assert_eq!(*before_cols.t_unix_ms.last().unwrap(), 7_190_000);

    // The 720th point fills the series and halves at once (720 -> 360, interval = 20 s).
    let trigger_i = SERIES_MAX_POINTS as u64;
    let trigger_t = trigger_i * 10_000;
    let trigger_cpu = trigger_i * 100;
    let trigger_mem = trigger_i * 1000;
    let trigger_peak = trigger_mem;
    clock.set(trigger_t);
    store.record_sample(
        job,
        attempt,
        &sample(Some(trigger_cpu), Some(trigger_mem), Some(trigger_peak)),
    );

    let SeriesRead::Points {
        interval_ms: after_interval,
        columns: after_cols,
        ..
    } = store.read(job, attempt, 0, u64::MAX)
    else {
        panic!("expected points after halving");
    };
    assert_eq!(after_interval, 20_000);
    assert_eq!(after_cols.len(), SERIES_MAX_POINTS / 2);
    assert!(after_cols.len() <= SERIES_MAX_POINTS);
    assert_eq!(after_cols.t_unix_ms[0], before_cols.t_unix_ms[1]);
    assert_eq!(*after_cols.t_unix_ms.last().unwrap(), trigger_t);

    for k in 0..(SERIES_MAX_POINTS / 2 - 1) {
        let a = 2 * k;
        let b = a + 1;
        assert_eq!(after_cols.t_unix_ms[k], before_cols.t_unix_ms[b]);
        assert_eq!(after_cols.cpu_usec_total[k], before_cols.cpu_usec_total[b]);
        assert_eq!(after_cols.memory_bytes[k], before_cols.memory_bytes[b]);
        assert_eq!(
            after_cols.memory_peak_bytes[k],
            before_cols.memory_peak_bytes[a].max(before_cols.memory_peak_bytes[b])
        );
    }
    let last_k = SERIES_MAX_POINTS / 2 - 1;
    let prev_odd = SERIES_MAX_POINTS - 2;
    assert_eq!(after_cols.t_unix_ms[last_k], trigger_t);
    assert_eq!(after_cols.cpu_usec_total[last_k], trigger_cpu);
    assert_eq!(after_cols.memory_bytes[last_k], trigger_mem);
    assert_eq!(
        after_cols.memory_peak_bytes[last_k],
        before_cols.memory_peak_bytes[prev_odd].max(trigger_peak)
    );
    for w in after_cols.t_unix_ms.windows(2) {
        assert_eq!(w[1] - w[0], 20_000, "timestamps must stay on the 20 s grid");
    }
    for w in after_cols.cpu_usec_total.windows(2) {
        assert!(w[0] <= w[1], "CPU counter must stay monotonic");
    }

    // Next sample is not due until the doubled 20 s interval elapses from trigger_t.
    let mut due = Vec::new();
    store.collect_due_fds(trigger_t + 10_000, &mut due);
    assert!(due.is_empty());
    store.collect_due_fds(trigger_t + 19_999, &mut due);
    assert!(due.is_empty());
    store.collect_due_fds(trigger_t + 20_000, &mut due);
    assert_eq!(due.len(), 1);
}

#[test]
fn halving_preserves_exact_grid_across_first_and_second_halving() {
    let mut series = AttemptSeries::new(1_000_000);
    let mut cpu = 0u64;

    // First 719 samples on the 10 s grid.
    for step in 1..SERIES_MAX_POINTS as u64 {
        let t = series.next_sample_ms();
        assert!(!series.is_due(t - 1));
        assert!(series.is_due(t));
        cpu += 100;
        series.record_sample(t, &sample(Some(cpu), Some(4096), Some(8192 + step)));
    }
    assert_eq!(series.interval_ms(), 10_000);
    assert_eq!(series.columns().len(), SERIES_MAX_POINTS - 1);
    for w in series.columns().t_unix_ms.windows(2) {
        assert_eq!(w[1] - w[0], 10_000);
    }

    // 720th point triggers immediate first halving (720 -> 360, interval = 20 s).
    let t_halve1 = series.next_sample_ms();
    assert_eq!(t_halve1, 1_000_000 + 7_200_000);
    cpu += 100;
    series.record_sample(t_halve1, &sample(Some(cpu), Some(4096), Some(99_999)));
    assert_eq!(series.interval_ms(), 20_000);
    assert_eq!(series.columns().len(), SERIES_MAX_POINTS / 2);
    assert_eq!(series.next_sample_ms(), t_halve1 + 20_000);
    for w in series.columns().t_unix_ms.windows(2) {
        assert_eq!(
            w[1] - w[0],
            20_000,
            "every adjacent pair after first halving must differ by 20 s"
        );
    }

    // Next 359 samples on the 20 s grid (len 361..=719).
    for step in 0..(SERIES_MAX_POINTS / 2 - 1) as u64 {
        let t = series.next_sample_ms();
        assert!(!series.is_due(t - 1));
        assert!(series.is_due(t));
        cpu += 200;
        series.record_sample(t, &sample(Some(cpu), Some(4096), Some(16_384 + step)));
    }
    assert_eq!(series.interval_ms(), 20_000);
    assert_eq!(series.columns().len(), SERIES_MAX_POINTS - 1);
    for w in series.columns().t_unix_ms.windows(2) {
        assert_eq!(
            w[1] - w[0],
            20_000,
            "every adjacent pair before second halving must differ by 20 s"
        );
    }

    // 720th point triggers immediate second halving (720 -> 360, interval = 40 s).
    let t_halve2 = series.next_sample_ms();
    assert_eq!(t_halve2, 1_000_000 + 14_400_000);
    cpu += 200;
    series.record_sample(t_halve2, &sample(Some(cpu), Some(4096), Some(88_888)));
    assert_eq!(series.interval_ms(), 40_000);
    assert_eq!(series.columns().len(), SERIES_MAX_POINTS / 2);
    assert_eq!(series.next_sample_ms(), t_halve2 + 40_000);
    for w in series.columns().t_unix_ms.windows(2) {
        assert_eq!(
            w[1] - w[0],
            40_000,
            "every adjacent pair after second halving must differ by 40 s"
        );
    }

    // Appending after the second halving keeps the exact 40 s spacing.
    let t_after2 = series.next_sample_ms();
    assert_eq!(t_after2, t_halve2 + 40_000);
    cpu += 400;
    series.record_sample(t_after2, &sample(Some(cpu), Some(4096), Some(32_768)));
    assert_eq!(series.columns().len(), SERIES_MAX_POINTS / 2 + 1);
    for w in series.columns().t_unix_ms.windows(2) {
        assert_eq!(
            w[1] - w[0],
            40_000,
            "post-second-halving point must cover a full 40 s step"
        );
    }
}

#[test]
fn late_ticks_up_to_900ms_for_one_hour_produce_no_drift() {
    let start_ms = 5_000_000u64;
    let mut series = AttemptSeries::new(start_ms);

    // Simulate 1 hour (360 intervals of 10 s) where every tick arrives up to 900 ms late.
    for k in 1..=360u64 {
        let scheduled = start_ms + k * 10_000;
        let late_ms = if k % 3 == 0 {
            900
        } else {
            ((k * 251) % 900) + 1
        };
        let tick_t = scheduled + late_ms;
        assert!(
            !series.is_due(scheduled - 1),
            "interval {k} must not be due before its scheduled grid time"
        );
        assert!(
            series.is_due(tick_t),
            "interval {k} must be due at {tick_t} (scheduled {scheduled})"
        );
        series.record_sample(tick_t, &sample(Some(k * 1_000), Some(8192), Some(16_384)));
        assert_eq!(
            series.next_sample_ms(),
            scheduled + 10_000,
            "next_sample_ms must stay on the fixed grid at interval {k}"
        );
    }

    assert_eq!(series.columns().len(), 360);
    assert_eq!(series.next_sample_ms(), start_ms + 3_610_000);

    // Missed > 1 whole step re-anchors and leaves a gap; backward clock also re-anchors.
    let stalled_t = start_ms + 3_645_000;
    series.record_sample(stalled_t, &sample(Some(400_000), Some(8192), Some(16_384)));
    assert_eq!(series.next_sample_ms(), stalled_t + 10_000);

    let backward_t = stalled_t - 20_000;
    series.record_sample(backward_t, &sample(Some(400_000), Some(8192), Some(16_384)));
    assert_eq!(series.next_sample_ms(), backward_t + 10_000);
}

#[test]
fn custom_point_interval_governs_schedule_and_halving() {
    let tmp = TempDir::new("rvisor-series-custom-interval");
    fs::write(tmp.0.join("memory.current"), "4096\n").unwrap();
    fs::write(tmp.0.join("memory.peak"), "8192\n").unwrap();
    fs::write(tmp.0.join("cpu.stat"), "usage_usec 100\n").unwrap();

    let clock = FakeClock::new(100_000);
    let interval = Duration::from_secs(2);
    let store = JobSeriesStore::with_config(
        true,
        interval,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );
    assert_eq!(store.point_interval(), interval);

    let job = JobId::new(8, 1);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(1);
    store.register_live_with_fds(
        job,
        attempt,
        epoch,
        Arc::new(CgroupSeriesFds::open(&tmp.0).expect("open fake cgroup fds")),
    );

    let mut due = Vec::new();
    store.collect_due_fds(101_999, &mut due);
    assert!(due.is_empty());
    store.collect_due_fds(102_000, &mut due);
    assert_eq!(due.len(), 1);
    due.clear();

    // Fill through the 720th point on the 2 s grid -> halves to 4 s.
    for step in 1..=SERIES_MAX_POINTS as u64 {
        let t = 100_000 + step * 2_000;
        clock.set(t);
        store.record_sample(
            job,
            attempt,
            &sample(Some(step * 10), Some(4096), Some(8192)),
        );
    }
    let SeriesRead::Points {
        interval_ms,
        columns,
        ..
    } = store.read(job, attempt, 0, u64::MAX)
    else {
        panic!("expected points after halving");
    };
    assert_eq!(interval_ms, 4_000);
    assert_eq!(columns.len(), SERIES_MAX_POINTS / 2);
    for w in columns.t_unix_ms.windows(2) {
        assert_eq!(w[1] - w[0], 4_000);
    }

    let halved_at = 100_000 + SERIES_MAX_POINTS as u64 * 2_000;
    store.collect_due_fds(halved_at + 3_999, &mut due);
    assert!(due.is_empty());
    store.collect_due_fds(halved_at + 4_000, &mut due);
    assert_eq!(due.len(), 1);
}
