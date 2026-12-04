use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::JobId;

use super::{
    DEFAULT_IDLE_TIMEOUT_MS, IdleActivityTracker, IdlePausePolicy, MAX_IDLE_TIMEOUT_MS,
    MIN_IDLE_TIMEOUT_MS,
};

#[test]
fn policy_validation_and_defaults() {
    // Omitting all fields yields None.
    assert_eq!(
        IdlePausePolicy::from_create_fields(None, None, None).unwrap(),
        None
    );
    assert_eq!(
        IdlePausePolicy::from_create_fields(None, Some(false), None).unwrap(),
        None
    );
    assert_eq!(
        IdlePausePolicy::from_create_fields(None, Some(false), Some(false)).unwrap(),
        None
    );

    // auto_pause=true defaults idle_timeout_ms and auto_resume=true.
    assert_eq!(
        IdlePausePolicy::from_create_fields(None, Some(true), None).unwrap(),
        Some(IdlePausePolicy {
            idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
            auto_pause: true,
            auto_resume: true,
        })
    );

    // Explicit auto_resume=false with auto_pause=true is preserved.
    assert_eq!(
        IdlePausePolicy::from_create_fields(Some(MIN_IDLE_TIMEOUT_MS), Some(true), Some(false))
            .unwrap(),
        Some(IdlePausePolicy {
            idle_timeout_ms: MIN_IDLE_TIMEOUT_MS,
            auto_pause: true,
            auto_resume: false,
        })
    );

    // Max boundary accepted.
    assert_eq!(
        IdlePausePolicy::from_create_fields(Some(MAX_IDLE_TIMEOUT_MS), Some(true), Some(true))
            .unwrap(),
        Some(IdlePausePolicy {
            idle_timeout_ms: MAX_IDLE_TIMEOUT_MS,
            auto_pause: true,
            auto_resume: true,
        })
    );

    // auto_resume=true without auto_pause is valid (manual stop + tunnel auto-wake).
    assert_eq!(
        IdlePausePolicy::from_create_fields(None, None, Some(true)).unwrap(),
        Some(IdlePausePolicy {
            idle_timeout_ms: 0,
            auto_pause: false,
            auto_resume: true,
        })
    );

    // idle_timeout_ms without auto_pause=true is rejected.
    assert!(IdlePausePolicy::from_create_fields(Some(5_000), None, None).is_err());
    assert!(IdlePausePolicy::from_create_fields(Some(5_000), Some(false), None).is_err());

    // Out-of-range idle_timeout_ms is rejected.
    assert!(
        IdlePausePolicy::from_create_fields(Some(MIN_IDLE_TIMEOUT_MS - 1), Some(true), None)
            .is_err()
    );
    assert!(
        IdlePausePolicy::from_create_fields(Some(MAX_IDLE_TIMEOUT_MS + 1), Some(true), None)
            .is_err()
    );
}

#[test]
fn activity_guard_blocks_pause_and_resets_timer_on_drop() {
    let clock = Arc::new(AtomicU64::new(1_000));
    let clock_fn = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::Acquire))
    };
    let tracker = Arc::new(IdleActivityTracker::with_clock(Some(clock_fn)));
    let job = JobId::new(0, 1);
    let policy = IdlePausePolicy::new_unchecked(500, true, true);

    tracker.register(job, 10, policy, 1_000);
    assert_eq!(tracker.policy_for(job), Some(policy));

    // Acquire activity guard at t=1_100; advance well past idle_timeout_ms.
    let guard = tracker.begin_activity(job, 1_100);
    clock.store(5_000, Ordering::Release);
    assert!(
        tracker.claim_due_pauses(5_000).is_empty(),
        "in-flight activity guard must prevent idle pause"
    );

    // Dropping guard at t=5_000 resets last_activity_ms to 5_000.
    drop(guard);
    assert!(
        tracker.claim_due_pauses(5_499).is_empty(),
        "idle timer must start strictly after guard drop"
    );
    assert_eq!(tracker.claim_due_pauses(5_500), vec![(job, 10, 0)]);
}

#[test]
fn single_flight_pause_and_resume_rearm() {
    let tracker = Arc::new(IdleActivityTracker::new());
    let job = JobId::new(0, 2);
    let policy = IdlePausePolicy::new_unchecked(1_000, true, true);
    tracker.register(job, 20, policy, 10_000);

    // First claim wins; second concurrent claim sees empty list while pause_in_flight.
    assert_eq!(tracker.claim_due_pauses(11_000), vec![(job, 20, 0)]);
    assert!(tracker.claim_due_pauses(12_000).is_empty());

    // Pause succeeds -> stays paused until resumed.
    tracker.finish_pause_attempt(job, 0, true, 11_050);
    assert!(tracker.claim_due_pauses(99_000).is_empty());

    // Resume increments generation and re-arms idle countdown from 20_000.
    tracker.mark_resumed(job, 20_000);
    assert!(tracker.claim_due_pauses(20_999).is_empty());
    assert_eq!(tracker.claim_due_pauses(21_000), vec![(job, 20, 1)]);
}

#[test]
fn stale_pause_completion_after_concurrent_resume_never_marks_paused() {
    let tracker = Arc::new(IdleActivityTracker::new());
    let job = JobId::new(0, 9);
    let policy = IdlePausePolicy::new_unchecked(1_000, true, true);
    tracker.register(job, 90, policy, 1_000);

    let claimed = tracker.claim_due_pauses(2_000);
    assert_eq!(claimed, vec![(job, 90, 0)]);

    // Simulate concurrent resume before the old pause attempt's finish callback runs.
    tracker.mark_resumed(job, 2_200);
    // Stale completion with old generation 0 must be ignored.
    tracker.finish_pause_attempt(job, 0, true, 2_250);
    tracker.mark_stopped_for_generation(job, 0);

    // Resumed sandbox remains eligible for auto-pause once its new idle window elapses.
    assert!(tracker.claim_due_pauses(3_199).is_empty());
    assert_eq!(tracker.claim_due_pauses(3_200), vec![(job, 90, 1)]);
}

#[test]
fn failed_pause_backs_off_monotonically_instead_of_spinning() {
    let tracker = Arc::new(IdleActivityTracker::new());
    let job = JobId::new(0, 3);
    let policy = IdlePausePolicy::new_unchecked(1_000, true, true);
    tracker.register(job, 30, policy, 1_000);

    assert_eq!(tracker.claim_due_pauses(2_000), vec![(job, 30, 0)]);
    // Concurrent newer activity at t=2_500 must not be moved backward by an older failure ts.
    tracker.touch(job, 2_500);
    tracker.finish_pause_attempt(job, 0, false, 2_100);

    // Must wait a full idle_timeout_ms from the monotonic max timestamp 2_500.
    assert!(tracker.claim_due_pauses(3_499).is_empty());
    assert_eq!(tracker.claim_due_pauses(3_500), vec![(job, 30, 0)]);
}

#[test]
fn auto_resume_only_policy_is_never_claimed_for_pause() {
    let tracker = Arc::new(IdleActivityTracker::new());
    let job = JobId::new(0, 4);
    let policy = IdlePausePolicy::from_create_fields(None, None, Some(true))
        .unwrap()
        .unwrap();
    tracker.register(job, 40, policy, 0);

    assert_eq!(tracker.policy_for(job), Some(policy));
    assert!(tracker.claim_due_pauses(1_000_000).is_empty());

    tracker.unregister(job);
    assert_eq!(tracker.policy_for(job), None);
}
