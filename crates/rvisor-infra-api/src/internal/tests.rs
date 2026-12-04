use super::codec::{base64_decode, base64_encode, percent_decode_query};
use super::*;
use std::time::{Duration, Instant};

#[test]
fn base64_rfc4648_vectors_and_strict_rejections() {
    let vectors: &[(&[u8], &str)] = &[
        (b"", ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foob", "Zm9vYg=="),
        (b"fooba", "Zm9vYmE="),
        (b"foobar", "Zm9vYmFy"),
    ];
    for &(raw, encoded) in vectors {
        assert_eq!(base64_encode(raw), encoded);
        assert_eq!(base64_decode(encoded).unwrap(), raw);
    }

    let all_bytes: Vec<u8> = (0u8..=255u8).collect();
    assert_eq!(
        base64_decode(&base64_encode(&all_bytes)).unwrap(),
        all_bytes
    );

    // Strict rejections: unpadded, invalid chars, non-canonical trailing bits, mid-stream padding.
    assert!(base64_decode("Zm8").is_err());
    assert!(base64_decode("Zm9$").is_err());
    assert!(base64_decode("Zh==").is_err());
    assert!(base64_decode("Zg==Zg==").is_err());
}

#[test]
fn percent_decode_query_handles_valid_and_rejects_malformed() {
    assert_eq!(percent_decode_query("db-primary").unwrap(), "db-primary");
    assert_eq!(
        percent_decode_query("my%2Dservice%20v2%2fblue").unwrap(),
        "my-service v2/blue"
    );
    assert!(percent_decode_query("bad%2").is_err());
    assert!(percent_decode_query("bad%GG").is_err());
    assert!(percent_decode_query("bad%FF").is_err());
}

#[test]
fn rfc8446_server_cert_verify_validation_strictly_rejects_oracles() {
    let sha256 = build_tls13_server_cert_verify_payload(&[0xaa; 32]).unwrap();
    assert_eq!(sha256.len(), 130);
    assert!(validate_tls13_server_cert_verify_payload(&sha256).is_ok());

    let sha384 = build_tls13_server_cert_verify_payload(&[0xbb; 48]).unwrap();
    assert_eq!(sha384.len(), 146);
    assert!(validate_tls13_server_cert_verify_payload(&sha384).is_ok());

    // Reject arbitrary lengths and non-TLS oracle payloads.
    assert!(build_tls13_server_cert_verify_payload(&[0x11; 16]).is_err());
    assert!(validate_tls13_server_cert_verify_payload(b"sign my arbitrary message").is_err());
    assert!(validate_tls13_server_cert_verify_payload(&sha256[..129]).is_err());

    // Reject mutated leading space.
    let mut bad_space = sha256.clone();
    bad_space[63] = b'_';
    assert!(validate_tls13_server_cert_verify_payload(&bad_space).is_err());

    // Reject client CertificateVerify context string.
    let mut client_ctx = Vec::with_capacity(130);
    client_ctx.extend_from_slice(&[0x20; 64]);
    client_ctx.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
    client_ctx.extend_from_slice(&[0xcc; 32]);
    assert!(validate_tls13_server_cert_verify_payload(&client_ctx).is_err());

    // Reject missing trailing NUL byte.
    let mut bad_nul = sha256;
    bad_nul[97] = b' ';
    assert!(validate_tls13_server_cert_verify_payload(&bad_nul).is_err());
}

#[test]
fn sign_rate_limiter_isolates_tenants_and_refills() {
    let limiter = SignRateLimiter::new(IngressSignRateLimit::new(10, 2));
    let t0 = Instant::now();
    assert!(limiter.try_acquire(10, t0).is_ok());
    assert!(limiter.try_acquire(10, t0).is_ok());
    assert!(limiter.try_acquire(10, t0).is_err());

    // Independent tenant 20 is unaffected by tenant 10's exhaustion.
    assert!(limiter.try_acquire(20, t0).is_ok());

    // After 100ms at 10 req/s, tenant 10 refills 1 token.
    assert!(
        limiter
            .try_acquire(10, t0 + Duration::from_millis(100))
            .is_ok()
    );
    assert!(
        limiter
            .try_acquire(10, t0 + Duration::from_millis(100))
            .is_err()
    );
}

#[test]
fn sign_rate_limiter_bounds_bucket_map_via_idle_prune_and_lru_eviction() {
    let limiter = SignRateLimiter::new_with_max_buckets(IngressSignRateLimit::new(10, 2), 4);
    let t0 = Instant::now();

    // Insert 4 distinct tenants at staggered timestamps, exhausting their burst tokens.
    for i in 1..=4u64 {
        let ts = t0 + Duration::from_millis(i);
        assert!(limiter.try_acquire(i, ts).is_ok());
        assert!(limiter.try_acquire(i, ts).is_ok());
        assert!(limiter.try_acquire(i, ts).is_err());
        assert!(limiter.bucket_count() <= 4);
    }
    assert_eq!(limiter.bucket_count(), 4);

    // Touch tenant 1 at t0 + 10ms so tenant 2 becomes the oldest-accessed active bucket.
    assert!(
        limiter
            .try_acquire(1, t0 + Duration::from_millis(10))
            .is_err()
    );

    // Churn 16 additional tenants without idle refill: map stays strictly <= 4 entries.
    for tid in 5..=20u64 {
        let ts = t0 + Duration::from_millis(10 + tid);
        assert!(limiter.try_acquire(tid, ts).is_ok());
        assert!(
            limiter.bucket_count() <= 4,
            "bucket_count {} exceeded cap 4 at tid={tid}",
            limiter.bucket_count()
        );
    }

    // Advance time well past full refill (2 tokens @ 10/s = 200ms) -> idle buckets prune cleanly.
    let t_idle = t0 + Duration::from_secs(2);
    assert!(limiter.try_acquire(999, t_idle).is_ok());
    assert_eq!(
        limiter.bucket_count(),
        1,
        "all idle full buckets should have been pruned before inserting tenant 999"
    );
}

#[test]
fn wake_demand_tracker_counts_starting_as_capacity_and_expires() {
    let tracker = WakeDemandTracker::new();
    let t0 = Instant::now();

    // ceil((3 + 2) / 2) = 3, capped at max_replicas=4.
    let r1 = tracker.record("svc", 3, 2, 0, 2, 4, Duration::from_secs(5), t0);
    assert_eq!(r1.desired_replicas, 3);
    assert_eq!(r1.delta_to_start, 3);
    let d1 = tracker.get("svc", t0).unwrap();
    assert_eq!(d1.starting_expires_at, Some(t0 + Duration::from_secs(5)));

    // One replica becomes ready; 2 are still starting -> capacity is 1 + 2 = 3.
    let t1 = t0 + Duration::from_millis(100);
    let r2 = tracker.record("svc", 5, 0, 1, 2, 4, Duration::from_secs(5), t1);
    assert_eq!(r2.desired_replicas, 3);
    assert_eq!(r2.delta_to_start, 0);
    let d2 = tracker.get("svc", t1).unwrap();
    assert_eq!(d2.starting_replicas, 2);
    // Zero-delta post must NOT extend starting_expires_at, though it refreshes desired expiry.
    assert_eq!(d2.starting_expires_at, Some(t0 + Duration::from_secs(5)));
    assert_eq!(d2.expires_at, t1 + Duration::from_secs(5));

    // After timeout elapses, demand expires and a fresh post starts from ready capacity.
    let t_exp = t0 + Duration::from_secs(6);
    assert!(tracker.get("svc", t_exp).is_none());
    let r3 = tracker.record("svc", 4, 0, 1, 2, 4, Duration::from_secs(5), t_exp);
    assert_eq!(r3.desired_replicas, 2);
    assert_eq!(r3.delta_to_start, 1);
}

#[test]
fn wake_demand_tracker_repeated_equal_posts_do_not_extend_starting_expiry() {
    let tracker = WakeDemandTracker::new();
    let t0 = Instant::now();
    let timeout = Duration::from_secs(5);

    // Initial post asks to start 2 replicas (ceil(3 / 2) = 2), expiring at t0 + 5s.
    let r1 = tracker.record("svc", 3, 0, 0, 2, 4, timeout, t0);
    assert_eq!(r1.desired_replicas, 2);
    assert_eq!(r1.delta_to_start, 2);

    // Repeated equal posts at t0+2s and t0+4s keep desired alive but must not extend
    // starting_expires_at beyond t0+5s.
    let t2 = t0 + Duration::from_secs(2);
    let r2 = tracker.record("svc", 3, 0, 0, 2, 4, timeout, t2);
    assert_eq!(r2.delta_to_start, 0);
    let d2 = tracker.get("svc", t2).unwrap();
    assert_eq!(d2.desired_replicas, 2);
    assert_eq!(d2.starting_replicas, 2);
    assert_eq!(d2.starting_expires_at, Some(t0 + timeout));
    assert_eq!(d2.expires_at, t2 + timeout);

    let t4 = t0 + Duration::from_secs(4);
    let r3 = tracker.record("svc", 3, 0, 0, 2, 4, timeout, t4);
    assert_eq!(r3.delta_to_start, 0);
    let d3 = tracker.get("svc", t4).unwrap();
    assert_eq!(d3.starting_expires_at, Some(t0 + timeout));
    assert_eq!(d3.expires_at, t4 + timeout);

    // At t0+5s: desired is still alive (expires at t0+9s), but starting expired ->
    // status sees starting_replicas == 0, and an equal post yields delta_to_start == 2 again.
    let t5 = t0 + Duration::from_secs(5);
    let d_at_exp = tracker.get("svc", t5).unwrap();
    assert_eq!(d_at_exp.desired_replicas, 2);
    assert_eq!(d_at_exp.starting_replicas, 0);
    assert_eq!(d_at_exp.starting_expires_at, None);

    let r4 = tracker.record("svc", 3, 0, 0, 2, 4, timeout, t5);
    assert_eq!(r4.desired_replicas, 2);
    assert_eq!(r4.delta_to_start, 2);
    let d4 = tracker.get("svc", t5).unwrap();
    assert_eq!(d4.starting_replicas, 2);
    assert_eq!(d4.starting_expires_at, Some(t5 + timeout));
}

#[test]
fn wake_demand_tracker_larger_demand_raises_by_diff_and_ready_reduces_delta() {
    let tracker = WakeDemandTracker::new();
    let t0 = Instant::now();
    let timeout = Duration::from_secs(5);

    // Initial: ready=0, queued=3, target=2 -> needed=2, delta=2.
    let r1 = tracker.record("svc", 3, 0, 0, 2, 6, timeout, t0);
    assert_eq!(r1.desired_replicas, 2);
    assert_eq!(r1.delta_to_start, 2);

    // Larger demand: ready=0, queued=7 -> needed=4, already starting=2 -> delta=2.
    let t1 = t0 + Duration::from_secs(1);
    let r2 = tracker.record("svc", 7, 0, 0, 2, 6, timeout, t1);
    assert_eq!(r2.desired_replicas, 4);
    assert_eq!(r2.delta_to_start, 2);
    // Raising starting refreshes starting_expires_at to the raising post's timeout.
    assert_eq!(
        tracker.get("svc", t1).unwrap().starting_expires_at,
        Some(t1 + timeout)
    );

    // 2 replicas become ready (2 still starting); demand rises to queued=10 (needed=5) ->
    // effective capacity = 2 ready + 2 starting = 4 -> delta = 1.
    let t2 = t0 + Duration::from_secs(2);
    let r3 = tracker.record("svc", 10, 0, 2, 2, 6, timeout, t2);
    assert_eq!(r3.desired_replicas, 5);
    assert_eq!(r3.delta_to_start, 1);

    // Fresh service with ready=3, queued=10 (needed=5) -> ready reduces delta to 2.
    let r4 = tracker.record("svc-warm", 10, 0, 3, 2, 6, timeout, t2);
    assert_eq!(r4.desired_replicas, 5);
    assert_eq!(r4.delta_to_start, 2);
}

#[test]
fn wake_demand_tracker_desired_stays_alive_under_periodic_reports_and_expires_without_them() {
    let tracker = WakeDemandTracker::new();
    let t0 = Instant::now();
    let timeout = Duration::from_secs(5);

    // Pool already has 2 ready replicas; periodic in-flight load reports keep desired=2 alive.
    for step in 0..4u64 {
        let ts = t0 + Duration::from_secs(step * 3);
        let r = tracker.record("svc", 0, 4, 2, 2, 4, timeout, ts);
        assert_eq!(r.desired_replicas, 2);
        assert_eq!(r.delta_to_start, 0);
        let d = tracker.get("svc", ts).unwrap();
        assert_eq!(d.desired_replicas, 2);
        assert_eq!(d.starting_replicas, 0);
        assert_eq!(d.starting_expires_at, None);
        assert_eq!(d.expires_at, ts + timeout);
    }

    // Last report was at t0 + 9s (expires at t0 + 14s). Alive at +13s, expired at +14s.
    assert_eq!(
        tracker
            .get("svc", t0 + Duration::from_secs(13))
            .unwrap()
            .desired_replicas,
        2
    );
    assert!(tracker.get("svc", t0 + Duration::from_secs(14)).is_none());
}

#[test]
fn wake_demand_tracker_rollback_handles_single_and_concurrent_failures() {
    let tracker = WakeDemandTracker::new();
    let t0 = Instant::now();
    let timeout = Duration::from_secs(5);

    // 1. Single call creates entry and fails -> entry removed, retry sees full delta.
    let r1 = tracker.record("svc", 3, 0, 0, 2, 6, timeout, t0);
    assert_eq!(r1.delta_to_start, 2);
    tracker.rollback(r1.undo.unwrap());
    assert!(tracker.get("svc", t0).is_none());

    // 2. Concurrent A (delta=2) and B (delta=1); B succeeds, A fails ->
    //    B's 1 starting replica remains; next post for needed=3 asks for delta=2.
    let a = tracker.record("svc", 3, 0, 0, 2, 6, timeout, t0);
    assert_eq!(a.delta_to_start, 2);
    let b = tracker.record("svc", 5, 0, 0, 2, 6, timeout, t0);
    assert_eq!(b.delta_to_start, 1);

    tracker.rollback(a.undo.unwrap());
    let after_a = tracker.get("svc", t0).unwrap();
    assert_eq!(after_a.starting_replicas, 1);
    assert!(after_a.starting_expires_at.is_some());

    // If B also fails after A rolled back, starting drops to 0 (never resurrects A).
    tracker.rollback(b.undo.unwrap());
    let after_both = tracker.get("svc", t0).unwrap();
    assert_eq!(after_both.starting_replicas, 0);
    assert_eq!(after_both.starting_expires_at, None);

    let retry = tracker.record("svc", 5, 0, 0, 2, 6, timeout, t0);
    assert_eq!(retry.desired_replicas, 3);
    assert_eq!(retry.delta_to_start, 3);
}
