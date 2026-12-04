use super::*;

#[test]
fn cubic_and_newreno_evolution_and_undo() {
    let mss = 1460u32;
    let mut hot = TcpHotRow {
        cwnd: 20 * mss,
        ssthresh: 100 * mss,
        srtt_us: 20_000,
        ..Default::default()
    };
    let mut warm = SackCubicRackRow {
        warm_flags: WARM_FLAG_FAST_CONV,
        ..Default::default()
    };
    let mut prior = PriorCongestionState::default();

    // Slow start grows cwnd.
    on_ack(
        CongestionAlgo::Cubic,
        &mut hot,
        &mut warm,
        mss,
        mss,
        100_000,
        false,
    );
    assert_eq!(hot.cwnd, 21 * mss);

    // Loss reduces cwnd to ~0.7 * cwnd (14 * mss).
    on_loss(
        CongestionAlgo::Cubic,
        &mut hot,
        &mut warm,
        mss,
        200_000,
        &mut prior,
    );
    assert_eq!(hot.cwnd, 14 * mss);
    assert_eq!(hot.ssthresh, 14 * mss);
    assert_eq!(warm.cubic_w_max, 21);

    // Spurious loss undo restores 21 * mss.
    assert!(undo_spurious_loss(&mut hot, &mut warm, &mut prior));
    assert_eq!(hot.cwnd, 21 * mss);

    // NewReno halves cwnd on loss and grows ~1 MSS per RTT in congestion avoidance.
    let mut hot_r = TcpHotRow {
        cwnd: 20 * mss,
        ssthresh: 20 * mss,
        srtt_us: 20_000,
        ..Default::default()
    };
    let mut warm_r = SackCubicRackRow::default();
    on_loss(
        CongestionAlgo::NewReno,
        &mut hot_r,
        &mut warm_r,
        mss,
        200_000,
        &mut prior,
    );
    assert_eq!(hot_r.cwnd, 10 * mss);
    for i in 0..10 {
        on_ack(
            CongestionAlgo::NewReno,
            &mut hot_r,
            &mut warm_r,
            mss,
            mss,
            300_000 + i * 1_000,
            false,
        );
    }
    assert_eq!(hot_r.cwnd, 11 * mss);
}

#[test]
fn hystart_css_entry_growth_revert_and_ca_exit() {
    let mss = 1460u32;
    let mut hot = TcpHotRow {
        cwnd: 20 * mss,
        ssthresh: u32::MAX,
        snd_una: 1000,
        snd_nxt: 2000,
        ..Default::default()
    };
    let mut warm = SackCubicRackRow::default();
    let mut hs = HyStartState::default();

    // Round 1: establish baseline min RTT = 10_000 us (10 ms).
    for i in 0..HYSTART_N_RTT_SAMPLE {
        hot.snd_una = 1000 + u32::from(i) * 100;
        hs.on_ack_rtt(
            &mut hot,
            Some(10_000 + u32::from(i) * 100),
            HYSTART_MIN_RTT_THRESH_US,
        );
    }
    assert!(!hs.in_css);

    // Round 2: advance snd_una past window_end (2000), RTT rises by 5 ms (>= 4 ms floor).
    hot.snd_una = 2000;
    hot.snd_nxt = 4000;
    for i in 0..HYSTART_N_RTT_SAMPLE {
        hot.snd_una = 2000 + u32::from(i) * 100;
        hs.on_ack_rtt(&mut hot, Some(15_000), HYSTART_MIN_RTT_THRESH_US);
    }
    assert!(
        hs.in_css,
        "should enter CSS after N_RTT_SAMPLE elevated RTTs"
    );
    assert_eq!(hs.css_baseline_min_rtt_us, 15_000);

    // In CSS, cwnd grows by acked / CSS_GROWTH_DIVISOR (1/4).
    let before = hot.cwnd;
    on_ack(
        CongestionAlgo::Cubic,
        &mut hot,
        &mut warm,
        mss,
        mss,
        50_000,
        hs.in_css,
    );
    assert_eq!(hot.cwnd, before + mss / HYSTART_CSS_GROWTH_DIVISOR);

    // Round 3: RTT drops back below css_baseline_min_rtt_us -> revert to standard slow start.
    hot.snd_una = 4000;
    hot.snd_nxt = 6000;
    for i in 0..HYSTART_N_RTT_SAMPLE {
        hot.snd_una = 4000 + u32::from(i) * 100;
        hs.on_ack_rtt(&mut hot, Some(12_000), HYSTART_MIN_RTT_THRESH_US);
    }
    assert!(
        !hs.in_css,
        "should revert to standard slow start when RTT drops"
    );

    // Round 4: RTT jumps again (+5 ms over 12 ms -> 17 ms) -> re-enter CSS.
    hot.snd_una = 6000;
    hot.snd_nxt = 8000;
    for i in 0..HYSTART_N_RTT_SAMPLE {
        hot.snd_una = 6000 + u32::from(i) * 100;
        hs.on_ack_rtt(&mut hot, Some(17_000), HYSTART_MIN_RTT_THRESH_US);
    }
    assert!(hs.in_css);

    // Advance through HYSTART_CSS_ROUNDS (5) rounds with elevated RTT -> exit to CA.
    for r in 0..HYSTART_CSS_ROUNDS {
        let base = 8000 + u32::from(r) * 2000;
        hot.snd_una = base;
        hot.snd_nxt = base + 2000;
        hs.on_ack_rtt(&mut hot, Some(18_000), HYSTART_MIN_RTT_THRESH_US);
    }
    assert!(!hs.in_css);
    assert_eq!(
        hot.ssthresh, hot.cwnd,
        "should exit CSS into CA with ssthresh = cwnd"
    );
}

#[test]
fn hystart_probe_ring_samples_microsecond_rtt() {
    let mut hs = HyStartState::default();
    for i in 1..=20u32 {
        hs.record_send(i * 1460, 16 * 1460, u64::from(i) * 100);
    }
    // First 16 probes stored; acknowledging up to 4*1460 yields RTT for probe 4.
    let rtt = hs.sample_probe_rtt(4 * 1460, 4 * 100 + 250);
    assert_eq!(rtt, Some(250));
    // More probes can now be recorded after freeing slots.
    hs.record_send(21 * 1460, 16 * 1460, 2100);
    let rtt2 = hs.sample_probe_rtt(21 * 1460, 2100 + 375);
    assert_eq!(rtt2, Some(375));
}
