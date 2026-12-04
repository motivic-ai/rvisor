use super::*;

#[test]
fn watermark_reconciliation_never_drops_unreflected_or_out_of_order_reservations() {
    let mut tracker = ReservationTracker::new(3);
    let wid = 77;
    let lt = LeaseTerm(1);

    let seq1 = tracker.record(wid, JobId::new(3, 1), 1000, 1024);
    let seq2 = tracker.record(wid, JobId::new(3, 2), 1500, 2048);
    assert_eq!(seq1, 1);
    assert_eq!(seq2, 2);
    assert_eq!(
        tracker.totals_for(wid),
        WorkerReservedTotals {
            cpu_millis: 2500,
            memory_mib: 3072,
            active_jobs: 2,
        }
    );

    // Telemetry sampled BEFORE either placement (watermark missing for shard 3).
    let t0 = WorkerTelemetryBatch {
        worker_id: wid,
        lease_term: lt,
        telemetry_seq: 1,
        observed_at_ms: 100,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 9,
            last_applied_sequence: 99,
        }],
    };
    assert_eq!(
        tracker.reconcile_telemetry(&t0, lt),
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 0,
            remaining_reservations: 2,
            effective_watermark: 0,
        }
    );
    assert_eq!(
        tracker.apply_to_capacity(wid, 4000, 8192, 0),
        (1500, 5120, 2)
    );

    // Telemetry reflecting ONLY seq1 (watermark = 1).
    let t1 = WorkerTelemetryBatch {
        worker_id: wid,
        lease_term: lt,
        telemetry_seq: 3,
        observed_at_ms: 200,
        free_cpu_millis: 3000,
        free_memory_mib: 7168,
        active_jobs: 1,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 3,
            last_applied_sequence: 1,
        }],
    };
    assert_eq!(
        tracker.reconcile_telemetry(&t1, lt),
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 1,
            remaining_reservations: 1,
            effective_watermark: 1,
        }
    );
    assert_eq!(
        tracker.apply_to_capacity(wid, 3000, 7168, 1),
        (1500, 5120, 2)
    );

    // Out-of-order older telemetry_seq=2 arrives late -> ignored completely!
    let stale = WorkerTelemetryBatch {
        telemetry_seq: 2,
        ..t0.clone()
    };
    assert_eq!(
        tracker.reconcile_telemetry(&stale, lt),
        TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
    );
    assert_eq!(tracker.total_count(), 1);

    // Newer telemetry_seq=4 reflecting seq2 (watermark = 2) drops seq2.
    let t2 = WorkerTelemetryBatch {
        telemetry_seq: 4,
        observed_at_ms: 300,
        free_cpu_millis: 1500,
        free_memory_mib: 5120,
        active_jobs: 2,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 3,
            last_applied_sequence: 2,
        }],
        ..t1
    };
    assert_eq!(
        tracker.reconcile_telemetry(&t2, lt),
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 1,
            remaining_reservations: 0,
            effective_watermark: 2,
        }
    );
    assert_eq!(
        tracker.apply_to_capacity(wid, 1500, 5120, 2),
        (1500, 5120, 2)
    );
}

#[test]
fn rejoin_lease_term_reset_duplicate_seq_and_record_with_seq_guards() {
    let mut tracker = ReservationTracker::new(4);
    let wid = 99;
    let lt1 = LeaseTerm(1);
    let lt2 = LeaseTerm(2);

    // Guard invalid sentinel sequences (0 and u64::MAX) without saturating next_seq.
    assert!(!tracker.record_with_seq(wid, 0, JobId::new(4, 10), 500, 512));
    assert!(!tracker.record_with_seq(wid, u64::MAX, JobId::new(4, 11), 500, 512));
    assert_eq!(tracker.total_count(), 0);

    // Normal allocation still starts at 1 (not poisoned by u64::MAX).
    let seq1 = tracker.record(wid, JobId::new(4, 1), 1000, 1024);
    assert_eq!(seq1, 1);

    // Duplicate (worker_id, shard_seq) is idempotent and NEVER double-counts totals.
    assert!(!tracker.record_with_seq(wid, seq1, JobId::new(4, 1), 1000, 1024));
    assert_eq!(
        tracker.totals_for(wid),
        WorkerReservedTotals {
            cpu_millis: 1000,
            memory_mib: 1024,
            active_jobs: 1,
        }
    );

    let seq2 = tracker.record(wid, JobId::new(4, 2), 500, 512);
    let seq3 = tracker.record(wid, JobId::new(4, 3), 500, 512);
    assert_eq!(seq2, 2);
    assert_eq!(seq3, 3);

    // Telemetry seq=50 under LeaseTerm(1) with duplicate shard_watermarks takes `.max()`.
    let b1 = WorkerTelemetryBatch {
        worker_id: wid,
        lease_term: lt1,
        telemetry_seq: 50,
        observed_at_ms: 1000,
        free_cpu_millis: 3000,
        free_memory_mib: 7168,
        active_jobs: 1,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![
            ShardWatermark {
                shard_id: 4,
                last_applied_sequence: 0,
            },
            ShardWatermark {
                shard_id: 4,
                last_applied_sequence: 2,
            },
            ShardWatermark {
                shard_id: 4,
                last_applied_sequence: 1,
            },
        ],
    };
    assert_eq!(
        tracker.reconcile_telemetry(&b1, lt1),
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 2,
            remaining_reservations: 1,
            effective_watermark: 2,
        }
    );

    // Duplicate non-zero telemetry_seq=50 is rejected.
    assert_eq!(
        tracker.reconcile_telemetry(&b1, lt1),
        TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
    );

    // Mismatched future lease_term != current_lease_term is rejected.
    let b_future = WorkerTelemetryBatch {
        lease_term: lt2,
        telemetry_seq: 1,
        ..b1.clone()
    };
    assert_eq!(
        tracker.reconcile_telemetry(&b_future, lt1),
        TelemetryReconcileOutcome::IgnoredStaleLease
    );

    // Worker rejoins under LeaseTerm(2) and resets telemetry_seq to 1: MUST be accepted!
    let b_rejoin = WorkerTelemetryBatch {
        lease_term: lt2,
        telemetry_seq: 1,
        observed_at_ms: 2000,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 4,
            last_applied_sequence: 3,
        }],
        ..b1
    };
    assert_eq!(
        tracker.reconcile_telemetry(&b_rejoin, lt2),
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 1,
            remaining_reservations: 0,
            effective_watermark: 3,
        }
    );
    // Duplicate telemetry_seq=1 under LeaseTerm(2) is rejected.
    assert_eq!(
        tracker.reconcile_telemetry(&b_rejoin, lt2),
        TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
    );
}
