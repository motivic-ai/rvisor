use super::*;

#[test]
fn token_bucket_enforces_bytes_and_packets_and_refills() {
    let mut limiter = SandboxRateLimiter::new(
        RateLimits {
            bytes_per_sec: 1000,
            burst_bytes: 1000,
            packets_per_sec: 2,
            burst_packets: 2,
        },
        0,
    );
    assert!(limiter.allow(400, 1, 0));
    assert!(limiter.allow(400, 1, 0));
    // Packet burst exhausted even though 200 bytes remain
    assert!(!limiter.allow(100, 1, 0));
    // After 500 ms: +1 packet, +500 bytes -> allowed
    assert!(limiter.allow(500, 1, 500));
    // Now 200 bytes left, 0 packets -> rejected
    assert!(!limiter.allow(100, 1, 500));
}

#[test]
fn zero_rate_and_default_burst_handling() {
    // Unlimited (rate == 0) always allows arbitrary packet/byte counts.
    let mut unlimited = SandboxRateLimiter::new(RateLimits::UNLIMITED, 100);
    assert!(unlimited.allow(u64::MAX / 2, u64::MAX / 2, 100));
    assert!(unlimited.allow(1_000_000, 10_000, 100));

    // burst == 0 defaults to the respective rate_per_sec.
    let mut defaulted = SandboxRateLimiter::new(
        RateLimits {
            bytes_per_sec: 500,
            burst_bytes: 0,
            packets_per_sec: 3,
            burst_packets: 0,
        },
        0,
    );
    assert_eq!(defaulted.limits().burst_bytes, 500);
    assert_eq!(defaulted.limits().burst_packets, 3);
    assert!(defaulted.allow(500, 3, 0));
    assert!(!defaulted.allow(1, 1, 0));
}

#[test]
fn single_packet_exceeding_burst_is_rejected_atomically() {
    let mut limiter = SandboxRateLimiter::new(
        RateLimits {
            bytes_per_sec: 1000,
            burst_bytes: 1000,
            packets_per_sec: 5,
            burst_packets: 5,
        },
        0,
    );
    // Single packet larger than byte burst is rejected without consuming packet tokens.
    assert!(!limiter.allow(1001, 1, 0));
    // All 5 packet tokens and 1000 byte tokens must still be intact.
    assert!(limiter.allow(1000, 5, 0));
    assert!(!limiter.allow(1, 1, 0));

    // Similarly, packet count exceeding packet burst does not consume byte tokens.
    let mut limiter2 = SandboxRateLimiter::new(
        RateLimits {
            bytes_per_sec: 1000,
            burst_bytes: 1000,
            packets_per_sec: 2,
            burst_packets: 2,
        },
        0,
    );
    assert!(!limiter2.allow(500, 3, 0));
    assert!(limiter2.allow(1000, 2, 0));
}

#[test]
fn backward_clock_jump_does_not_refill_or_underflow() {
    let mut limiter = SandboxRateLimiter::new(
        RateLimits {
            bytes_per_sec: 1000,
            burst_bytes: 1000,
            packets_per_sec: 2,
            burst_packets: 2,
        },
        10_000,
    );
    assert!(limiter.allow(1000, 2, 10_000));
    assert!(!limiter.allow(1, 1, 10_000));

    // Clock jumps backward to 5_000 ms: no refill, no panic/underflow.
    assert!(!limiter.allow(1, 1, 5_000));
    assert!(!limiter.allow(1, 1, 0));

    // Advancing past original last_refill_ms (10_000 -> 11_000) refills normally.
    assert!(limiter.allow(1000, 2, 11_000));
}

#[test]
fn refill_saturates_at_exact_burst_cap() {
    let mut limiter = SandboxRateLimiter::new(
        RateLimits {
            bytes_per_sec: 1000,
            burst_bytes: 500,
            packets_per_sec: 10,
            burst_packets: 4,
        },
        0,
    );
    // Drain completely.
    assert!(limiter.allow(500, 4, 0));
    assert!(!limiter.allow(1, 1, 0));

    // Wait 60 seconds (would generate 60_000 bytes / 600 packets uncapped).
    // Must saturate at burst cap: 500 bytes, 4 packets.
    assert!(!limiter.allow(501, 1, 60_000));
    assert!(!limiter.allow(1, 5, 60_000));
    assert!(limiter.allow(500, 4, 60_000));
    assert!(!limiter.allow(1, 1, 60_000));
}
