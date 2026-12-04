use super::*;

fn default_rows() -> (TcpHotRow, SackCubicRackRow) {
    let hot = TcpHotRow {
        srtt_us: 20_000,
        ..TcpHotRow::default()
    };
    let warm = SackCubicRackRow::default();
    (hot, warm)
}

#[test]
fn rtt_and_min_rtt_tracking_ignores_ambiguous_retransmit() {
    let mut tracker = SentSegTracker::new();
    let (hot, mut warm) = default_rows();

    tracker.record_sent(1000, 2000, 10_000, false);
    tracker.record_sent(2000, 3000, 15_000, false);

    // First cumulative ACK at t=30_000 => RTT = 20_000 us.
    let sample1 = tracker.rack_update(&mut warm, &hot, 1000, 2000, &[], false, 30_000);
    assert_eq!(sample1, Some(20_000));
    assert_eq!(warm.rack_min_rtt_us, 20_000);
    assert_eq!(warm.rack_xmit_ts_us, 10_000);
    assert_eq!(warm.rack_end_seq, 2000);

    // Faster second ACK at t=25_000 => RTT = 10_000 us lowers min_rtt.
    let sample2 = tracker.rack_update(&mut warm, &hot, 2000, 3000, &[], false, 25_000);
    assert_eq!(sample2, Some(10_000));
    assert_eq!(warm.rack_min_rtt_us, 10_000);

    // Retransmitted segment ACKed faster than min_rtt (5_000 < 10_000) is ambiguous and ignored.
    tracker.record_sent(3000, 4000, 30_000, false);
    tracker.record_sent(3000, 4000, 50_000, true);
    let sample_ambig = tracker.rack_update(&mut warm, &hot, 3000, 4000, &[], false, 55_000);
    assert_eq!(sample_ambig, None);
    assert_eq!(warm.rack_min_rtt_us, 10_000);

    // Retransmitted segment ACKed after >= min_rtt (12_000 >= 10_000) is accepted.
    tracker.record_sent(4000, 5000, 60_000, false);
    tracker.record_sent(4000, 5000, 70_000, true);
    let sample_ok = tracker.rack_update(&mut warm, &hot, 4000, 5000, &[], false, 82_000);
    assert_eq!(sample_ok, Some(12_000));
    assert_eq!(warm.rack_min_rtt_us, 10_000);
}

#[test]
fn rack_reorder_window_and_loss_marking() {
    let mut tracker = SentSegTracker::new();
    let (mut hot, mut warm) = default_rows();
    let mut scoreboard = SackScoreboard::new(1000);

    // Send 3 segments at t = 1_000, 2_000, 3_000.
    tracker.record_sent(0, 1000, 1_000, false);
    tracker.record_sent(1000, 2000, 2_000, false);
    tracker.record_sent(2000, 3000, 3_000, false);

    // Segment 2 is SACKed at t = 23_000 => rack_rtt = 20_000, min_rtt = 20_000, reo_wnd = 5_000.
    scoreboard.insert_range(2000, 3000);
    let rtt = tracker.rack_update(&mut warm, &hot, 0, 0, &[(2000, 3000)], false, 23_000);
    assert_eq!(rtt, Some(20_000));
    assert_eq!(warm.rack_reo_wnd_us, 5_000);

    // At t = 25_999, seg 0 due at 1_000 + 20_000 + 5_000 = 26_000 -> not lost yet.
    let (lost_early, wait_early) = tracker.rack_detect_loss(&warm, &scoreboard, 0, 25_999);
    assert_eq!(lost_early, None);
    assert_eq!(wait_early, Some(26_000));

    // At t = 26_000, seg 0 is marked lost; seg 1 is due at 27_000.
    let (lost_at_due, wait_next) = tracker.rack_detect_loss(&warm, &scoreboard, 0, 26_000);
    assert_eq!(lost_at_due, Some((0, 1000)));
    assert_eq!(wait_next, Some(27_000));

    // With dup_acks >= 3 and no reordering seen, reo_wnd drops to 0.
    hot.dup_acks = 3;
    tracker.rack_update(&mut warm, &hot, 0, 0, &[], false, 26_500);
    assert_eq!(warm.rack_reo_wnd_us, 0);

    // DSACK marks WARM_FLAG_REORDERED and scales reorder window up (capped at srtt).
    tracker.rack_update(&mut warm, &hot, 0, 0, &[], true, 27_000);
    assert_ne!(warm.warm_flags & WARM_FLAG_REORDERED, 0);
    assert_ne!(warm.warm_flags & WARM_FLAG_DSACK_SEEN, 0);
    assert!(warm.rack_reo_wnd_us > 0 && warm.rack_reo_wnd_us <= hot.srtt_us);
}

#[test]
fn tlp_probe_scheduling_and_last_unacked_range() {
    let (mut hot, mut warm) = default_rows();
    let mss = 1460;

    // No flight => no TLP.
    assert_eq!(
        SentSegTracker::compute_tlp_deadline(&hot, &warm, 0, mss, 500_000, 100_000),
        0
    );

    // Multi-segment flight: PTO = max(2 * srtt, TLP_MIN_PTO_US) = 40_000 us.
    assert_eq!(
        SentSegTracker::compute_tlp_deadline(&hot, &warm, mss * 2, mss, 500_000, 100_000),
        140_000
    );

    // Single-segment flight adds WCDelAckT (200_000 us).
    assert_eq!(
        SentSegTracker::compute_tlp_deadline(&hot, &warm, mss, mss, 500_000, 100_000),
        340_000
    );

    // Never schedule TLP at or after RTO deadline.
    assert_eq!(
        SentSegTracker::compute_tlp_deadline(&hot, &warm, mss, mss, 340_000, 100_000),
        0
    );

    // Very small SRTT clamps to TLP_MIN_PTO_US.
    hot.srtt_us = 500;
    assert_eq!(
        SentSegTracker::compute_tlp_deadline(&hot, &warm, mss * 2, mss, 500_000, 100_000),
        100_000 + TLP_MIN_PTO_US
    );

    // Unmeasured SRTT (0) uses 1s fallback.
    hot.srtt_us = 0;
    assert_eq!(
        SentSegTracker::compute_tlp_deadline(&hot, &warm, mss * 2, mss, 0, 100_000),
        1_100_000
    );

    // TLP already in flight disables scheduling another.
    warm.warm_flags |= WARM_FLAG_TLP_IN_FLIGHT;
    assert_eq!(
        SentSegTracker::compute_tlp_deadline(&hot, &warm, mss * 2, mss, 0, 100_000),
        0
    );

    // `last_unacked_range` returns the last tracked unacked segment (clamped to snd_una)
    // and falls back to [snd_nxt - min(flight, mss), snd_nxt) when empty.
    let mut tracker = SentSegTracker::new();
    assert_eq!(tracker.last_unacked_range(1000, 1000, mss), None);
    assert_eq!(
        tracker.last_unacked_range(1000, 4000, mss),
        Some((2540, 4000))
    );

    tracker.record_sent(1000, 2000, 1_000, false);
    tracker.record_sent(2000, 3200, 2_000, false);
    assert_eq!(
        tracker.last_unacked_range(1000, 3200, mss),
        Some((2000, 3200))
    );
    assert_eq!(
        tracker.last_unacked_range(2500, 3200, mss),
        Some((2500, 3200))
    );
}

#[test]
fn sequence_wrap_around_safety() {
    let mut tracker = SentSegTracker::new();
    let (hot, mut warm) = default_rows();
    let mut scoreboard = SackScoreboard::new(1024);

    let s0 = u32::MAX - 2047; // 0xffff_f800
    let s1 = s0.wrapping_add(1024); // 0xffff_fc00
    let s2 = s1.wrapping_add(1024); // 0x0000_0000 (wrapped!)
    let s3 = s2.wrapping_add(1024); // 0x0000_0400

    tracker.record_sent(s0, s1, 10_000, false);
    tracker.record_sent(s1, s2, 11_000, false);
    tracker.record_sent(s2, s3, 12_000, false);

    // SACK the post-wrap segment [s2, s3) at t = 32_000 => RTT = 20_000, reo_wnd = 5_000.
    scoreboard.insert_range(s2, s3);
    let rtt = tracker.rack_update(&mut warm, &hot, s0, s0, &[(s2, s3)], false, 32_000);
    assert_eq!(rtt, Some(20_000));
    assert_eq!(warm.rack_end_seq, s3);

    // At t = 35_000, [s0, s1) is due (10_000 + 20_000 + 5_000) and marked lost.
    let (lost, next_wait) = tracker.rack_detect_loss(&warm, &scoreboard, s0, 35_000);
    assert_eq!(lost, Some((s0, s1)));
    assert_eq!(next_wait, Some(36_000));

    // Cumulative ACK across wrap boundary prunes [s0, s1) and [s1, s2), keeping [s2, s3).
    tracker.prune_acked(s2);
    assert_eq!(tracker.last_unacked_range(s2, s3, 1460), Some((s2, s3)));

    // Prune past s3 leaves no unacked records.
    tracker.prune_acked(s3);
    assert_eq!(tracker.last_unacked_range(s3, s3, 1460), None);
}
