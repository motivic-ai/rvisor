use super::*;

fn make_updater() -> (VvarPage, VvarUpdater) {
    let page = VvarPage::new();
    // SAFETY: `page` stays alive and pinned on the heap inside `Box<AlignedPage>` for
    // the test; `updater` is the sole writer.
    let updater = unsafe { VvarUpdater::from_raw(page.as_mut_ptr()) }.expect("VvarUpdater");
    (page, updater)
}

#[test]
fn bracketed_sampling_stops_early_on_good_bracket_and_picks_narrowest() {
    // 1 GHz => 1 tick = 1 ns. SAMPLE_GOOD_NS = 2_000, SAMPLE_MAX_NS = 20_000.
    let freq = 1_000_000_000u64;

    // 1. Stops early on try 2 once width <= SAMPLE_GOOD_NS.
    let brackets = [(100u64, 5_100u64), (10_000, 11_000), (20_000, 20_100)];
    let mut idx = 0usize;
    let mut calls = 0usize;
    let res = sample_clocks_bracketed(
        freq,
        || {
            let (c0, c1) = brackets[idx / 2];
            let val = if idx.is_multiple_of(2) { c0 } else { c1 };
            idx += 1;
            val
        },
        || {
            calls += 1;
            (calls as u64 * 1_000, calls as u64 * 2_000)
        },
    );
    assert_eq!(res, Some((10_500, 2_000, 4_000)));
    assert_eq!(calls, 2, "must stop early on <= SAMPLE_GOOD_NS");

    // 2. No try <= SAMPLE_GOOD_NS, picks narrowest <= SAMPLE_MAX_NS across SAMPLE_TRIES.
    let widths = [15_000u64, 8_000, 19_000, 5_000, 12_000];
    let mut try_i = 0usize;
    let mut half = 0usize;
    let mut clock_calls = 0u64;
    let res = sample_clocks_bracketed(
        freq,
        || {
            let base = 100_000 + try_i as u64 * 50_000;
            let w = widths[try_i];
            if half == 0 {
                half = 1;
                base
            } else {
                half = 0;
                try_i += 1;
                base + w
            }
        },
        || {
            clock_calls += 1;
            (clock_calls, clock_calls * 10)
        },
    );
    // Narrowest is index 3 (width 5_000, base = 250_000, mid = 252_500, mono = 4).
    assert_eq!(res, Some((252_500, 4, 40)));
    assert_eq!(try_i, SAMPLE_TRIES);

    // 3. Every try exceeds SAMPLE_MAX_NS -> None (skip calibration).
    let mut t = 0u64;
    let res = sample_clocks_bracketed(
        freq,
        || {
            let out = t;
            t += SAMPLE_MAX_NS + 1_000;
            out
        },
        || (1_000_000, 2_000_000),
    );
    assert_eq!(res, None);
}

#[test]
fn calibrate_with_counter_skips_when_all_brackets_are_too_wide() {
    let (_page, mut u) = make_updater();
    let freq = 1_000_000_000u64;

    // First calibration succeeds with a tight 100 ns bracket.
    let mut reads = [1_000u64, 1_100u64].into_iter();
    let d1 = u
        .calibrate_with_counter(
            freq,
            || reads.next().unwrap(),
            || 1_200,
            || (10_000_000, 20_000_000),
            |_| {},
        )
        .expect("first calibration");
    assert!(d1.is_calibrated());

    // Second calibration has every bracket > SAMPLE_MAX_NS: must skip without changing
    // seq, vvar fields, or last_sample.
    let mut c = 1_000_000_000u64;
    let d2 = u
        .calibrate_with_counter(
            freq,
            || {
                let v = c;
                c += SAMPLE_MAX_NS + 5_000;
                v
            },
            || panic!("publish_counter must not run when sample is skipped"),
            || (2_000_000_000, 2_020_000_000),
            |_| panic!("raise_syscall_clock must not run when sample is skipped"),
        )
        .expect("skipped calibration returns current snapshot");
    assert_eq!(d2, d1);
    assert_eq!(u.last_sample, Some((1_050, 10_000_000)));
}

#[test]
fn short_interval_after_off_period_calibration_keeps_previous_sample_and_rate() {
    // Issue #438: an off-period calibration (e.g. thaw after snapshot) sooner than
    // TRACKING_MIN_INTERVAL_NS must not divide sample noise by a tiny interval.
    let (_page, mut u) = make_updater();
    let nominal = 1_000_000_000u64;
    let true_rate = 1_000_200_000u64; // +200 ppm from nominal

    let mut mono = 10_000_000_000u64;
    let mut real = 1_700_000_000_000_000_000u64;
    let mut ctr = 1_000_000_000u64;

    // t = 0: initial calibration (publishes nominal).
    u.recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
        .expect("t=0");

    // t = 1s: establishes measured rate (+200 ppm).
    mono += 1_000_000_000;
    real += 1_000_000_000;
    ctr += true_rate;
    let d1 = u
        .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
        .expect("t=1s");
    assert_eq!(u.last_rate, Some(u128::from(true_rate)));
    let saved_sample = u.last_sample;

    // t = 1.001s (1 ms later, with 500 ns sample noise = 500 ppm if divided by 1 ms!):
    // must publish last_rate and keep saved_sample unchanged.
    let noisy_mono = mono + 1_000_000 + 500;
    let noisy_real = real + 1_000_000 + 500;
    let short_ctr = ctr + true_rate / 1_000;
    let d_short = u
        .recalibrate_tracking(
            noisy_mono,
            noisy_real,
            short_ctr,
            nominal,
            || short_ctr,
            |_| {},
        )
        .expect("short interval");
    assert_eq!(d_short.cntfrq_hz, true_rate);
    assert_eq!(
        u.last_sample, saved_sample,
        "short interval must keep older sample"
    );
    assert!(d_short.mono_base_ns >= d1.mono_base_ns);

    // t = 2s (full 1 s after saved_sample): measures the exact true_rate (no 500 ppm
    // noise spike from the 1 ms off-period call) and slews to drain the remaining ~200 us
    // initial lead over the next second.
    mono += 1_000_000_000;
    real += 1_000_000_000;
    ctr += true_rate;
    let _d2 = u
        .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
        .expect("t=2s");
    assert_eq!(
        u.last_rate,
        Some(u128::from(true_rate)),
        "full interval after short calibration must recover true rate without noise amplification"
    );

    // t = 3s: the initial 200 us lead has drained, so published frequency settles to true_rate.
    mono += 1_000_000_000;
    real += 1_000_000_000;
    ctr += true_rate;
    let d3 = u
        .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
        .expect("t=3s");
    assert!(
        d3.cntfrq_hz.abs_diff(true_rate) <= 1_000,
        "published frequency should settle to true rate once lead drains: got {}",
        d3.cntfrq_hz
    );
}

#[test]
fn tracking_follows_host_slew_beyond_500_ppm_without_unbounded_lead() {
    // Issue #439: host runs at nominal for 10 s, then slews by +2,000 ppm (host clock
    // runs 0.2% slower than counter, still within TRACKING_MAX_NOMINAL_ERROR_PPM = 10,000).
    // Lead must stay bounded and drain back near zero instead of growing 1.5 ms/s forever.
    let (_page, mut u) = make_updater();
    let nominal = 1_000_000_000u64;
    let mut mono = 1_000_000_000u64;
    let mut real = 1_700_000_000_000_000_000u64;
    let mut ctr = 0u64;

    let mut prev_mono_base = 0u64;
    for _ in 0..10 {
        let d = u
            .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
            .expect("nominal phase");
        assert!(d.mono_base_ns >= prev_mono_base);
        prev_mono_base = d.mono_base_ns;
        mono += 1_000_000_000;
        real += 1_000_000_000;
        ctr += nominal;
    }

    // Now host clock advances 0.2% slower per counter second (+2,000 ppm counter rate).
    let slewed_ticks_per_host_sec = 1_002_000_000u64;
    let mut max_lead_ns = 0u64;
    let mut last_lead_ns = 0u64;
    for _ in 0..20 {
        let d = u
            .recalibrate_tracking(mono, real, ctr, nominal, || ctr, |_| {})
            .expect("slewed phase");
        assert!(d.mono_base_ns >= prev_mono_base, "monotonicity violated");
        prev_mono_base = d.mono_base_ns;
        last_lead_ns = d.mono_base_ns.saturating_sub(mono);
        max_lead_ns = max_lead_ns.max(last_lead_ns);
        mono += 1_000_000_000;
        real += 1_000_000_000;
        ctr += slewed_ticks_per_host_sec;
    }
    // Only the single transition interval's ~2 ms transient lead can appear, and after
    // 20 seconds of draining at up to 500 ppm/s it must have drained back to ~0.
    assert!(
        max_lead_ns <= 3_000_000,
        "lead grew unboundedly during 2000 ppm slew: max_lead_ns={max_lead_ns}"
    );
    assert!(
        last_lead_ns <= 10_000,
        "transient lead did not drain after 20 s: last_lead_ns={last_lead_ns}"
    );

    // An extreme slew exceeding TRACKING_MAX_NOMINAL_ERROR_PPM (e.g. +20,000 ppm) falls
    // back to syscalls and raises the syscall clock so no unbounded lead can persist.
    mono += 1_000_000_000;
    real += 1_000_000_000;
    ctr += 1_020_000_000;
    let mut raised_to = None;
    let err = u.recalibrate_tracking(mono, real, ctr, nominal, || ctr, |f| raised_to = Some(f));
    assert_eq!(err, Err(VvarError::InvalidFrequency));
    assert!(raised_to.is_some());
    assert!(!u.snapshot().is_calibrated());
}
