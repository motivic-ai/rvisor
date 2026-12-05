use std::time::Duration;

use super::*;

#[test]
fn watermarks_are_monotonic_and_sorted_by_shard() {
    let mut tracker = WatermarkTracker::new();
    assert!(tracker.is_empty());

    tracker.record_applied(JobId::new(7, 10));
    tracker.record_applied(JobId::new(2, 5));
    tracker.record_applied(JobId::new(7, 4)); // out-of-order older seq must not regress
    tracker.record_applied(JobId::new(2, 19));
    tracker.record_applied(JobId::new(0, 1));

    assert_eq!(tracker.len(), 3);
    assert_eq!(tracker.get(0), Some(1));
    assert_eq!(tracker.get(2), Some(19));
    assert_eq!(tracker.get(7), Some(10));
    assert_eq!(tracker.get(99), None);

    assert_eq!(
        tracker.snapshot(),
        vec![
            ShardWatermark {
                shard_id: 0,
                last_applied_sequence: 1,
            },
            ShardWatermark {
                shard_id: 2,
                last_applied_sequence: 19,
            },
            ShardWatermark {
                shard_id: 7,
                last_applied_sequence: 10,
            },
        ]
    );
}

#[test]
fn build_telemetry_batch_computes_free_capacity_and_monotonic_deadlines() {
    let mut watermarks = WatermarkTracker::new();
    watermarks.record_applied(JobId::new(3, 42));
    watermarks.record_applied(JobId::new(1, 9));

    let mut activity = JobActivityTracker::new();
    activity.register(JobId::new(1, 9), 1_700_000_001_000);
    activity.register(JobId::new(3, 42), 1_700_000_002_500);

    let now = Instant::now();
    let batch = build_telemetry_batch(&TelemetrySnapshotInput {
        worker_id: 17,
        lease_term: LeaseTerm(4),
        locality: WorkerLocality {
            region_id: 2,
            az_id: 5,
            vpc_id: 9001,
        },
        total_cpu_millis: 8000,
        used_cpu_millis: 2500,
        total_memory_mib: 16_384,
        used_memory_mib: 1024,
        active_jobs: 3,
        pending_exits: 1,
        draining: true,
        drain_deadline: now.checked_add(Duration::from_millis(45_000)),
        reclaim_notice_received: true,
        reclaim_deadline: now.checked_add(Duration::from_millis(90_000)),
        exposure_bytes: 512 * 1024 * 1024,
        drain_rate_bps: 200 * 1024 * 1024,
        watermarks: &watermarks,
        job_activity: &activity,
        now,
    });

    assert_eq!(batch.worker_id, 17);
    assert_eq!(batch.lease_term, LeaseTerm(4));
    assert_eq!(batch.region_id, 2);
    assert_eq!(batch.az_id, 5);
    assert_eq!(batch.vpc_id, 9001);
    assert_eq!(batch.free_cpu_millis, 5500);
    assert_eq!(batch.free_memory_mib, 15_360);
    assert_eq!(batch.active_jobs, 3);
    assert_eq!(batch.pending_exits, 1);
    assert!(batch.draining);
    assert_eq!(batch.drain_deadline_ms, 45_000);
    assert!(batch.reclaim_notice_received);
    assert_eq!(batch.reclaim_deadline_ms, 90_000);
    assert_eq!(batch.exposure_bytes, 512 * 1024 * 1024);
    assert_eq!(batch.drain_rate_bps, 200 * 1024 * 1024);
    assert_eq!(
        batch.watermarks,
        vec![
            ShardWatermark {
                shard_id: 1,
                last_applied_sequence: 9,
            },
            ShardWatermark {
                shard_id: 3,
                last_applied_sequence: 42,
            },
        ]
    );
    assert_eq!(
        batch.job_activity,
        vec![
            JobActivitySample {
                job_id: JobId::new(1, 9),
                last_active_ms: 1_700_000_001_000,
            },
            JobActivitySample {
                job_id: JobId::new(3, 42),
                last_active_ms: 1_700_000_002_500,
            },
        ]
    );
}

#[test]
fn job_activity_tracker_is_monotonic_and_detects_network_deltas() {
    let mut tracker = JobActivityTracker::new();
    let j1 = JobId::new(0, 10);
    let j2 = JobId::new(0, 20);
    assert!(tracker.is_empty());

    // Unregistered jobs are ignored.
    tracker.record_activity(j1, 5_000);
    assert!(!tracker.observe_network_frames(j1, 10, 5_000));
    assert_eq!(tracker.get(j1), None);

    tracker.register(j1, 1_000);
    tracker.register(j2, 1_000);
    assert_eq!(tracker.len(), 2);

    // Zero initial frames does not advance timestamp.
    assert!(!tracker.observe_network_frames(j1, 0, 2_000));
    assert_eq!(tracker.get(j1), Some(1_000));

    // Frame increase advances timestamp; flat count does not.
    assert!(tracker.observe_network_frames(j1, 4, 2_500));
    assert_eq!(tracker.get(j1), Some(2_500));
    assert!(!tracker.observe_network_frames(j1, 4, 3_000));
    assert_eq!(tracker.get(j1), Some(2_500));

    // Monotonicity: older timestamps never regress last_active_ms.
    tracker.record_activity(j1, 2_000);
    assert_eq!(tracker.get(j1), Some(2_500));
    tracker.record_activity(j1, 4_000);
    assert_eq!(tracker.get(j1), Some(4_000));

    // Unregister removes the job from snapshots.
    tracker.unregister(j2);
    assert_eq!(
        tracker.snapshot(),
        vec![JobActivitySample {
            job_id: j1,
            last_active_ms: 4_000,
        }]
    );
}
