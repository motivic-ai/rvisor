use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use rvisor_protocol::JobId;

use super::{
    EgressBandwidthBucket, EgressBandwidthHandle, EgressBandwidthLimit, EgressBandwidthStats,
};

#[test]
fn unlimited_allows_arbitrary_bursts_with_zero_throttling() {
    let bucket = EgressBandwidthBucket::new(EgressBandwidthLimit::UNLIMITED, 1_000);
    assert!(!bucket.is_capped());
    assert_eq!(bucket.limit(), EgressBandwidthLimit::UNLIMITED);
    assert_eq!(EgressBandwidthLimit::UNLIMITED.effective_burst_bytes(), 0);

    for i in 0..10_000u64 {
        assert!(bucket.try_consume(65_536, 1_000 + (i / 100)));
    }
    // Even huge frames pass when uncapped.
    assert!(bucket.try_consume(10_000_000, 1_000));

    let stats = bucket.stats();
    assert_eq!(
        stats,
        EgressBandwidthStats {
            limit: EgressBandwidthLimit::UNLIMITED,
            passed_frames: 0,
            passed_bytes: 0,
            throttled_frames: 0,
            throttled_bytes: 0,
        }
    );
}

#[test]
fn constructors_and_proportional_mig_share() {
    assert_eq!(
        EgressBandwidthLimit::from_bps(123_456, 4_096),
        EgressBandwidthLimit {
            bits_per_sec: 123_456,
            burst_bytes: 4_096,
        }
    );
    assert_eq!(
        EgressBandwidthLimit::from_mbps(100, 0).bits_per_sec,
        100_000_000
    );
    assert_eq!(
        EgressBandwidthLimit::from_gbps(10, 0).bits_per_sec,
        10_000_000_000
    );

    // Default burst: 100 ms of sustained rate floored at 64 KiB.
    assert_eq!(
        EgressBandwidthLimit::from_mbps(1, 0).effective_burst_bytes(),
        EgressBandwidthLimit::DEFAULT_MIN_BURST_BYTES
    );
    assert_eq!(
        EgressBandwidthLimit::from_gbps(1, 0).effective_burst_bytes(),
        1_000_000_000 / 8 / 10
    );
    assert_eq!(
        EgressBandwidthLimit::from_mbps(100, 8_192).effective_burst_bytes(),
        8_192
    );

    // Proportional MIG shares.
    assert_eq!(
        EgressBandwidthLimit::proportional_share(0, 1, 7, 65_536),
        EgressBandwidthLimit::UNLIMITED
    );
    assert_eq!(
        EgressBandwidthLimit::proportional_share(10_000_000_000, 0, 7, 65_536),
        EgressBandwidthLimit::UNLIMITED
    );
    assert_eq!(
        EgressBandwidthLimit::proportional_share(10_000_000_000, 7, 7, 65_536),
        EgressBandwidthLimit::from_bps(10_000_000_000, 65_536)
    );
    assert_eq!(
        EgressBandwidthLimit::proportional_share(10_000_000_000, 9, 7, 65_536),
        EgressBandwidthLimit::from_bps(10_000_000_000, 65_536)
    );
    assert_eq!(
        EgressBandwidthLimit::proportional_share(10_000_000_000, 2, 0, 65_536),
        EgressBandwidthLimit::from_bps(10_000_000_000, 65_536)
    );
    let one_seventh = EgressBandwidthLimit::proportional_share(10_000_000_000, 1, 7, 65_536);
    assert_eq!(one_seventh.bits_per_sec, 10_000_000_000 / 7);
    assert_eq!(one_seventh.burst_bytes, 65_536);

    // Tiny non-zero share clamps to at least 1 bps (never silently uncapped).
    let tiny = EgressBandwidthLimit::proportional_share(1, 1, 100, 0);
    assert_eq!(tiny.bits_per_sec, 1);
    assert!(tiny.is_capped());
}

#[test]
fn sustained_pacing_accuracy_10mbps_and_fractional_mig_share() {
    // 10 Mbps = 1,250,000 bytes/sec = 1,000 packets/sec of 1,250 B each.
    // Initial burst = 12,500 B (10 packets). Over 10,000 ms (10 s), theoretical total is
    // 10 + 10,000 = 10,010 packets = 12,512,500 bytes.
    let limit = EgressBandwidthLimit::from_mbps(10, 12_500);
    let bucket = EgressBandwidthBucket::new(limit, 0);

    let mut passed = 0u64;
    let mut throttled = 0u64;
    for ms in 0..=10_000u64 {
        // Attempt 2 packets every ms (2x the sustained rate) to saturate the bucket.
        for _ in 0..2 {
            if bucket.try_consume(1_250, ms) {
                passed += 1;
            } else {
                throttled += 1;
            }
        }
    }

    assert_eq!(passed, 10_010);
    let stats = bucket.stats();
    assert_eq!(stats.passed_frames, 10_010);
    assert_eq!(stats.passed_bytes, 10_010 * 1_250);
    assert_eq!(stats.throttled_frames, throttled);
    assert_eq!(stats.throttled_bytes, throttled * 1_250);

    // Fractional MIG share: 1/7 of 10 Gbps = 1,428,571,428 bps (~178,571 B/ms).
    // Burst must be >= 1 ms of sustained bytes (~179 KB) at millisecond refill granularity so
    // each 1 ms refill is not clamped below the sustained rate; verify zero rounding drift
    // (< 1 packet error) over 1,000 ms.
    let mig_burst = 256_000u64;
    let mig_limit = EgressBandwidthLimit::proportional_share(10_000_000_000, 1, 7, mig_burst);
    let mig_bucket = EgressBandwidthBucket::new(mig_limit, 0);
    for ms in 0..=1_000u64 {
        // Offer 150 * 1500 B = 225,000 B/ms (> ~178,571 B/ms) to saturate every millisecond.
        for _ in 0..150 {
            mig_bucket.try_consume(1_500, ms);
        }
    }
    let mig_stats = mig_bucket.stats();
    let expected_bytes = mig_burst + (mig_limit.bits_per_sec / 8);
    let diff = mig_stats.passed_bytes.abs_diff(expected_bytes);
    assert!(
        diff <= 1_500,
        "fractional MIG share drifted: passed={} expected={} diff={}",
        mig_stats.passed_bytes,
        expected_bytes,
        diff
    );

    // Default burst (64 KiB floor when 100 ms of rate < 64 KiB, e.g. 1 Mbps -> 12.5 KB)
    // still allows a full 64 KiB GSO frame to pass and exhausts the burst.
    let gso_bucket = EgressBandwidthBucket::new(EgressBandwidthLimit::from_mbps(1, 0), 500);
    assert!(gso_bucket.try_consume(65_536, 500));
    assert!(!gso_bucket.try_consume(1, 500));
}

#[test]
fn burst_clamping_oversized_rejection_and_dynamic_updates() {
    // 8 Mbps = 1,000 bytes/ms, burst = 4,000 B.
    let limit = EgressBandwidthLimit::from_mbps(8, 4_000);
    let bucket = EgressBandwidthBucket::new(limit, 100);

    // Drain initial burst completely.
    assert!(bucket.try_consume(4_000, 100));
    assert!(!bucket.try_consume(1, 100));

    // After a long idle period (10 seconds = 10,000,000 bytes worth of refill), burst must
    // still clamp strictly to 4,000 B.
    assert!(bucket.try_consume(4_000, 10_100));
    assert!(!bucket.try_consume(1, 10_100));

    // Zero-byte frame passes even when bucket is empty.
    assert!(bucket.try_consume(0, 10_100));

    // Refill fully, then send an oversized packet (4,001 B > 4,000 B burst): must be rejected
    // cleanly without consuming or corrupting tokens.
    assert!(!bucket.try_consume(4_001, 20_100));
    // Full 4,000 B burst must still be intact.
    assert!(bucket.try_consume(4_000, 20_100));
    assert!(!bucket.try_consume(1, 20_100));

    // Refill to 4,000 B, then tighten cap to 1,500 B burst via set_limit: existing tokens must
    // be clamped immediately to 1,500 B (no free extra burst).
    assert!(bucket.try_consume(1_000, 30_100)); // triggers refill to 4,000 -> leaves 3,000
    bucket.set_limit(EgressBandwidthLimit::from_mbps(8, 1_500), 30_100);
    assert_eq!(bucket.limit(), EgressBandwidthLimit::from_mbps(8, 1_500));
    assert!(bucket.try_consume(1_500, 30_100));
    assert!(!bucket.try_consume(1, 30_100));

    // Lifting the cap via UNLIMITED unblocks immediately.
    bucket.set_limit(EgressBandwidthLimit::UNLIMITED, 30_100);
    assert!(!bucket.is_capped());
    assert!(bucket.try_consume(1_000_000, 30_100));

    // Re-applying a cap initializes tokens to the new full burst.
    bucket.set_limit(EgressBandwidthLimit::from_mbps(8, 3_000), 30_100);
    assert!(bucket.is_capped());
    assert!(bucket.try_consume(3_000, 30_100));
    assert!(!bucket.try_consume(1, 30_100));

    // Verify EgressBandwidthHandle delegates cleanly.
    let handle = EgressBandwidthHandle::new(JobId::new(1, 42), Arc::new(bucket));
    assert_eq!(handle.job_id(), JobId::new(1, 42));
    assert!(handle.is_capped());
    assert_eq!(handle.limit(), EgressBandwidthLimit::from_mbps(8, 3_000));
    handle.set_limit(EgressBandwidthLimit::UNLIMITED, 30_200);
    assert!(!handle.is_capped());
}

#[test]
fn multithreaded_lock_free_stress_never_exceeds_theoretical_budget() {
    // 80 Mbps = 10,000 bytes/ms, initial burst = 20,000 bytes.
    // Over 500 ms elapsed, theoretical maximum deliverable bytes is:
    //   20,000 + 500 * 10,000 = 5,020,000 bytes.
    let limit = EgressBandwidthLimit::from_mbps(80, 20_000);
    let bucket = Arc::new(EgressBandwidthBucket::new(limit, 0));
    let clock_ms = Arc::new(AtomicU64::new(0));

    const THREADS: usize = 4;
    const STEPS: u64 = 500;
    const ATTEMPTS_PER_MS_PER_THREAD: usize = 10;
    const PKT_BYTES: u64 = 1_000;

    let mut joins = Vec::with_capacity(THREADS);
    for _ in 0..THREADS {
        let b = Arc::clone(&bucket);
        let c = Arc::clone(&clock_ms);
        joins.push(thread::spawn(move || {
            let mut local_passed = 0u64;
            for step in 0..=STEPS {
                // Advance shared monotonic clock to at least `step`.
                c.fetch_max(step, Ordering::AcqRel);
                let now = c.load(Ordering::Acquire);
                for _ in 0..ATTEMPTS_PER_MS_PER_THREAD {
                    if b.try_consume(PKT_BYTES, now) {
                        local_passed += PKT_BYTES;
                    }
                }
            }
            local_passed
        }));
    }

    let mut total_passed = 0u64;
    for j in joins {
        total_passed += j.join().unwrap();
    }

    let stats = bucket.stats();
    assert_eq!(stats.passed_bytes, total_passed);
    assert_eq!(
        stats.passed_frames + stats.throttled_frames,
        (THREADS as u64) * (STEPS + 1) * (ATTEMPTS_PER_MS_PER_THREAD as u64)
    );

    let theoretical_max_bytes = 20_000 + STEPS * 10_000;
    assert!(
        total_passed <= theoretical_max_bytes,
        "concurrent refill exceeded theoretical budget: passed={} > max={}",
        total_passed,
        theoretical_max_bytes
    );
    // Also verify it actually utilized a meaningful fraction of the budget (not stuck at 0).
    assert!(
        total_passed >= theoretical_max_bytes / 2,
        "unexpectedly low concurrent throughput: passed={} vs max={}",
        total_passed,
        theoretical_max_bytes
    );
}
