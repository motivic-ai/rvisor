use super::super::*;
use super::{FakeClock, sample};

#[test]
fn exact_interval_peak_can_drop_and_sampled_peak_uses_interval_endpoints() {
    let clock = FakeClock::new(1_000_000);
    let store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );
    let exact_job = JobId::new(1, 10);
    let sampled_job = JobId::new(1, 11);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(3);
    store.register_live(exact_job, attempt, epoch);
    store.register_live(sampled_job, attempt, epoch);

    // Exact kernel peaks: peak spikes to 120 MiB in interval 1, drops to 48 MiB in interval 2.
    clock.set(1_010_000);
    store.record_sample(
        exact_job,
        attempt,
        &sample(
            Some(1_000_000),
            Some(40 * 1024 * 1024),
            Some(120 * 1024 * 1024),
        ),
    );
    clock.set(1_020_000);
    store.record_sample(
        exact_job,
        attempt,
        &sample(
            Some(2_000_000),
            Some(42 * 1024 * 1024),
            Some(48 * 1024 * 1024),
        ),
    );
    assert_eq!(
        store.read(exact_job, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![1_010_000, 1_020_000],
                cpu_usec_total: vec![1_000_000, 2_000_000],
                memory_bytes: vec![40 * 1024 * 1024, 42 * 1024 * 1024],
                memory_peak_bytes: vec![120 * 1024 * 1024, 48 * 1024 * 1024],
            },
        }
    );

    // Without kernel peak: peaks_sampled is true and each interval peak is
    // the larger of memory.current at the two ends of that interval.
    clock.set(1_010_000);
    store.record_sample(
        sampled_job,
        attempt,
        &sample(Some(1_000_000), Some(90 * 1024 * 1024), None),
    );
    clock.set(1_020_000);
    store.record_sample(
        sampled_job,
        attempt,
        &sample(Some(2_000_000), Some(30 * 1024 * 1024), None),
    );
    clock.set(1_030_000);
    store.record_sample(
        sampled_job,
        attempt,
        &sample(Some(3_000_000), Some(50 * 1024 * 1024), None),
    );
    assert_eq!(
        store.read(sampled_job, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: true,
            columns: SeriesColumns {
                t_unix_ms: vec![1_010_000, 1_020_000, 1_030_000],
                cpu_usec_total: vec![1_000_000, 2_000_000, 3_000_000],
                memory_bytes: vec![90 * 1024 * 1024, 30 * 1024 * 1024, 50 * 1024 * 1024],
                memory_peak_bytes: vec![90 * 1024 * 1024, 90 * 1024 * 1024, 50 * 1024 * 1024],
            },
        }
    );
}

#[test]
fn missing_cpu_or_memory_produces_gap_never_zero() {
    let clock = FakeClock::new(0);
    let store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );
    let job = JobId::new(1, 20);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(1);
    store.register_live(job, attempt, epoch);

    // Interval 1: valid (including explicit Some(0) CPU, which is valid and not missing).
    clock.set(10_000);
    store.record_sample(job, attempt, &sample(Some(0), Some(4096), Some(4096)));

    // Interval 2: missing CPU -> produces a gap, never a zero.
    clock.set(20_000);
    store.record_sample(job, attempt, &sample(None, Some(8192), Some(16384)));

    // Interval 3: missing memory -> produces a gap, never a zero.
    clock.set(30_000);
    store.record_sample(job, attempt, &sample(Some(500), None, None));

    // Interval 4: valid again.
    clock.set(40_000);
    store.record_sample(
        job,
        attempt,
        &sample(Some(1_000), Some(12_288), Some(16_384)),
    );

    assert_eq!(
        store.read(job, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![10_000, 40_000],
                cpu_usec_total: vec![0, 1_000],
                memory_bytes: vec![4096, 12_288],
                memory_peak_bytes: vec![4096, 16_384],
            },
        }
    );
}

#[test]
fn range_read_filters_inclusive_bounds() {
    let clock = FakeClock::new(0);
    let store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );
    let job = JobId::new(3, 1);
    let attempt = Attempt(2);
    let epoch = PlacementEpoch(9);
    store.register_live(job, attempt, epoch);

    for i in 1..=5u64 {
        clock.set(i * 10_000);
        store.record_sample(
            job,
            attempt,
            &sample(Some(i * 50), Some(i * 1024), Some(i * 1024)),
        );
    }

    // Exact inclusive bounds [20_000, 40_000].
    assert_eq!(
        store.read(job, attempt, 20_000, 40_000),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![20_000, 30_000, 40_000],
                cpu_usec_total: vec![100, 150, 200],
                memory_bytes: vec![2048, 3072, 4096],
                memory_peak_bytes: vec![2048, 3072, 4096],
            },
        }
    );

    // Non-overlapping window and inverted bounds return empty columns (not NeverSampled).
    assert_eq!(
        store.read(job, attempt, 60_000, 90_000),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns::default(),
        }
    );
    assert_eq!(
        store.read(job, attempt, 40_000, 20_000),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns::default(),
        }
    );
}

#[test]
fn exited_retention_and_cap_evict_oldest_exited_and_never_live() {
    let clock = FakeClock::new(0);
    let retention = Duration::from_secs(60);
    let store =
        JobSeriesStore::with_config(true, SERIES_POINT_INTERVAL, retention, 2, clock.clock());

    let live_job = JobId::new(4, 1);
    let ex1 = JobId::new(4, 2);
    let ex2 = JobId::new(4, 3);
    let ex3 = JobId::new(4, 4);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(1);

    for job in [live_job, ex1, ex2, ex3] {
        store.register_live(job, attempt, epoch);
    }

    clock.set(10_000);
    for job in [live_job, ex1, ex2, ex3] {
        store.record_sample(job, attempt, &sample(Some(100), Some(4096), None));
    }

    // Exit ex1 at t=15s, ex2 at t=20s, ex3 at t=25s -> cap=2 evicts ex1 (oldest exited).
    clock.set(15_000);
    store.finish_attempt(
        ex1,
        attempt,
        epoch,
        Some(&sample(Some(150), Some(4096), None)),
    );
    clock.set(20_000);
    store.finish_attempt(
        ex2,
        attempt,
        epoch,
        Some(&sample(Some(200), Some(4096), None)),
    );
    clock.set(25_000);
    store.finish_attempt(
        ex3,
        attempt,
        epoch,
        Some(&sample(Some(250), Some(4096), None)),
    );

    assert_eq!(store.live_count(), 1);
    assert_eq!(store.exited_count(), 2);
    assert_eq!(store.read(ex1, attempt, 0, u64::MAX), SeriesRead::Expired);
    assert!(matches!(
        store.read(ex2, attempt, 0, u64::MAX),
        SeriesRead::Points { .. }
    ));
    assert!(matches!(
        store.read(ex3, attempt, 0, u64::MAX),
        SeriesRead::Points { .. }
    ));
    // Live attempt is never evicted.
    assert!(matches!(
        store.read(live_job, attempt, 0, u64::MAX),
        SeriesRead::Points { .. }
    ));

    // Advance past ex2's 60 s retention (t=80s): ex2 expires, ex3 (exited at 25s) remains.
    clock.set(80_000);
    assert_eq!(store.read(ex2, attempt, 0, u64::MAX), SeriesRead::Expired);
    assert!(matches!(
        store.read(ex3, attempt, 0, u64::MAX),
        SeriesRead::Points { .. }
    ));
    assert!(matches!(
        store.read(live_job, attempt, 0, u64::MAX),
        SeriesRead::Points { .. }
    ));

    // Advance past ex3's retention (t=85s): ex3 expires, live attempt still intact.
    clock.set(85_000);
    assert_eq!(store.read(ex3, attempt, 0, u64::MAX), SeriesRead::Expired);
    assert!(matches!(
        store.read(live_job, attempt, 0, u64::MAX),
        SeriesRead::Points { .. }
    ));
}

#[test]
fn reads_return_all_three_no_sample_reasons() {
    let clock = FakeClock::new(1_000);
    let store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );

    let unknown = JobId::new(5, 1);
    let never = JobId::new(5, 2);
    let bare = JobId::new(5, 3);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(1);

    // Unknown attempt -> Expired.
    assert_eq!(
        store.read(unknown, attempt, 0, u64::MAX),
        SeriesRead::Expired
    );

    // Known attempt with no samples -> NeverSampled (both live and exited without final sample).
    store.register_live(never, attempt, epoch);
    assert_eq!(
        store.read(never, attempt, 0, u64::MAX),
        SeriesRead::NeverSampled
    );
    store.finish_attempt(never, attempt, epoch, None);
    assert_eq!(
        store.read(never, attempt, 0, u64::MAX),
        SeriesRead::NeverSampled
    );

    // Bare job -> RuntimeHasNoCgroup (both live and after exit).
    store.register_bare(bare, attempt, epoch);
    assert_eq!(
        store.read(bare, attempt, 0, u64::MAX),
        SeriesRead::RuntimeHasNoCgroup
    );
    store.finish_bare(bare, attempt, epoch);
    assert_eq!(
        store.read(bare, attempt, 0, u64::MAX),
        SeriesRead::RuntimeHasNoCgroup
    );

    // Store running without a cgroup hook -> RuntimeHasNoCgroup for every read.
    let no_cg = JobSeriesStore::with_config(
        false,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );
    assert_eq!(
        no_cg.read(unknown, attempt, 0, u64::MAX),
        SeriesRead::RuntimeHasNoCgroup
    );
}

#[test]
fn cpu_counter_never_decreases_within_attempt_and_final_point_captured_on_exit() {
    let clock = FakeClock::new(0);
    let store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );
    let job = JobId::new(6, 1);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(2);
    store.register_live(job, attempt, epoch);

    clock.set(10_000);
    store.record_sample(job, attempt, &sample(Some(5_000), Some(1024), Some(2048)));
    clock.set(20_000);
    // Simulate a regressed CPU reading: clamped to previous maximum.
    store.record_sample(job, attempt, &sample(Some(4_000), Some(2048), Some(4096)));
    // Exit mid-interval at 23 s with a readable cgroup.
    clock.set(23_000);
    store.finish_attempt(
        job,
        attempt,
        epoch,
        Some(&sample(Some(6_500), Some(3072), Some(8192))),
    );

    assert_eq!(
        store.read(job, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![10_000, 20_000, 23_000],
                cpu_usec_total: vec![5_000, 5_000, 6_500],
                memory_bytes: vec![1024, 2048, 3072],
                memory_peak_bytes: vec![2048, 4096, 8192],
            },
        }
    );
}

#[test]
fn late_sample_after_exit_folds_higher_peak_into_final_point() {
    let clock = FakeClock::new(1_000_000);
    let store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        clock.clock(),
    );
    let job = JobId::new(7, 1);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(4);
    store.register_live(job, attempt, epoch);

    // First regular point.
    clock.set(1_010_000);
    store.record_sample(
        job,
        attempt,
        &sample(Some(1_000), Some(10 * 1024 * 1024), Some(20 * 1024 * 1024)),
    );

    // Simulate tick reading+resetting a high peak (120 MiB) just before exit.
    let earlier_tick_sample = sample(Some(1_900), Some(30 * 1024 * 1024), Some(120 * 1024 * 1024));

    // Attempt finishes first with a lower post-reset peak (45 MiB).
    clock.set(1_020_050);
    store.finish_attempt(
        job,
        attempt,
        epoch,
        Some(&sample(
            Some(2_050),
            Some(42 * 1024 * 1024),
            Some(45 * 1024 * 1024),
        )),
    );

    // The racing tick now records its earlier sample batch.
    store.record_samples_batch(&[(job, attempt, earlier_tick_sample)], 1_020_000);

    // Final point carries the higher peak (120 MiB) and nothing else from the late sample.
    assert_eq!(
        store.read(job, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![1_010_000, 1_020_050],
                cpu_usec_total: vec![1_000, 2_050],
                memory_bytes: vec![10 * 1024 * 1024, 42 * 1024 * 1024],
                memory_peak_bytes: vec![20 * 1024 * 1024, 120 * 1024 * 1024],
            },
        }
    );

    // A subsequent late sample with a lower peak does not lower the final point's peak.
    store.record_sample(
        job,
        attempt,
        &sample(Some(9_999), Some(1024), Some(50 * 1024 * 1024)),
    );
    assert_eq!(
        store.read(job, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![1_010_000, 1_020_050],
                cpu_usec_total: vec![1_000, 2_050],
                memory_bytes: vec![10 * 1024 * 1024, 42 * 1024 * 1024],
                memory_peak_bytes: vec![20 * 1024 * 1024, 120 * 1024 * 1024],
            },
        }
    );
}
