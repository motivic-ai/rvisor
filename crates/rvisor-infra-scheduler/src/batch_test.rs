use super::*;
use crate::table::{WorkerHostMeta, WorkerRow};
use rvisor_protocol::HostArch;

#[test]
fn promote_at_converts_once_and_clamps() {
    let now = Instant::now();
    assert_eq!(batch_promote_at(1_000, 5_000, now), now);
    assert_eq!(
        batch_promote_at(6_500, 5_000, now),
        now + Duration::from_millis(1_500)
    );
    assert_eq!(
        batch_promote_at(u64::MAX, 5_000, now),
        now + Duration::from_millis(MAX_BATCH_DEFER_MS)
    );
}

#[test]
fn backlog_pops_due_in_deadline_order_and_windows_rotate() {
    let now = Instant::now();
    let mut b = BatchBacklog::new();
    for i in 0..5u64 {
        b.insert(now + Duration::from_secs(10 - i), JobId::new(0, i + 1));
    }
    assert_eq!(b.pop_due(now), None);
    assert_eq!(b.next_promotion(), Some(now + Duration::from_secs(6)));

    let ids = |w: Vec<(Instant, JobId)>| w.into_iter().map(|(_, j)| j.sequence).collect::<Vec<_>>();
    assert_eq!(ids(b.window(2)), vec![5, 4]);
    assert_eq!(ids(b.window(2)), vec![3, 2]);
    assert_eq!(ids(b.window(2)), vec![1]);
    assert_eq!(ids(b.window(2)), vec![5, 4]);
    b.rewind();
    assert_eq!(ids(b.window(2)), vec![5, 4]);

    let later = now + Duration::from_secs(7);
    assert_eq!(b.pop_due(later).map(|(_, j)| j.sequence), Some(5));
    assert_eq!(b.pop_due(later).map(|(_, j)| j.sequence), Some(4));
    assert_eq!(b.pop_due(later), None);
    assert_eq!(b.len(), 3);
}

#[test]
fn fleet_room_keeps_headroom_and_subtracts_reservations() {
    let now = Instant::now();
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
    let mut table = WorkerTable::new();
    for (wid, free, draining) in [(1u64, 4000u32, 0u8), (2, 3000, 0), (3, 4000, 1)] {
        table.upsert(
            WorkerRow {
                worker_id: wid,
                lease_term: 1,
                shape_class: 1,
                free_cpu_millis: free,
                free_memory_mib: free * 2,
                total_cpu_millis: 4000,
                total_memory_mib: 8000,
                draining,
                ..Default::default()
            },
            meta,
        );
    }
    table.refresh_host_eligibility(now);
    let mut res = ReservationTracker::new(0);
    res.record(1, JobId::new(0, 9), 500, 1000);
    res.record(3, JobId::new(0, 10), 500, 1000);

    let mut room = FleetRoom::measure(&table, &res, 1);
    assert_eq!(
        room,
        FleetRoom {
            cpu_millis: 4000 + 3000 - 500 - 4000,
            memory_mib: 8000 + 6000 - 1000 - 8000,
        }
    );
    assert_eq!(
        FleetRoom::measure(&table, &res, 2),
        FleetRoom {
            cpu_millis: 1250,
            memory_mib: 2500,
        }
    );
    assert!(room.take(2000, 2000));
    assert!(!room.take(600, 100));
    assert!(room.take(500, 3000));
    assert!(!room.take(1, 0));

    table.set_draining(2, true);
    table.refresh_host_eligibility(now);
    assert_eq!(
        FleetRoom::measure(&table, &res, 1),
        FleetRoom {
            cpu_millis: 4000 - 500 - 2000,
            memory_mib: 8000 - 1000 - 4000,
        }
    );
}

#[test]
fn effective_batch_room_shards_takes_max_with_floor_one() {
    assert_eq!(effective_batch_room_shards(0, 0, 0), 1);
    assert_eq!(effective_batch_room_shards(1, 0, 1), 1);
    assert_eq!(effective_batch_room_shards(1, 3, 2), 3);
    assert_eq!(effective_batch_room_shards(4, 2, 3), 4);
    assert_eq!(effective_batch_room_shards(1, 2, 5), 5);
}

#[test]
fn telemetry_watermarks_divide_fleet_room_and_drop_when_worker_departs_or_drains() {
    use crate::reservations::{ShardWatermark, WorkerTelemetryBatch};
    use rvisor_protocol::LeaseTerm;

    let now = Instant::now();
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
    let mut table = WorkerTable::new();
    for wid in [1u64, 2] {
        table.upsert(
            WorkerRow {
                worker_id: wid,
                lease_term: 1,
                shape_class: 1,
                free_cpu_millis: 4000,
                free_memory_mib: 8000,
                total_cpu_millis: 4000,
                total_memory_mib: 8000,
                ..Default::default()
            },
            meta,
        );
    }
    table.refresh_host_eligibility(now);

    let mut res = ReservationTracker::new(0);
    assert_eq!(res.telemetry_shard_count(&table), 1);
    assert_eq!(
        FleetRoom::measure(&table, &res, 1),
        FleetRoom {
            cpu_millis: 4000,
            memory_mib: 8000,
        }
    );

    // Worker 1 reports watermarks from shard 0 and shard 1 -> 2 distinct shards.
    res.reconcile_telemetry(
        &WorkerTelemetryBatch {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            telemetry_seq: 1,
            observed_at_ms: 100,
            free_cpu_millis: 4000,
            free_memory_mib: 8000,
            active_jobs: 0,
            draining: false,
            reclaim_notice_ms: 0,
            shard_watermarks: vec![
                ShardWatermark {
                    shard_id: 0,
                    last_applied_sequence: 1,
                },
                ShardWatermark {
                    shard_id: 1,
                    last_applied_sequence: 4,
                },
            ],
        },
        LeaseTerm(1),
    );
    assert_eq!(res.telemetry_shard_count(&table), 2);
    assert_eq!(
        FleetRoom::measure(&table, &res, 1),
        FleetRoom {
            cpu_millis: 2000,
            memory_mib: 4000,
        }
    );

    // Worker 2 reports shard 2 -> 3 distinct shards ({0, 1, 2}).
    res.reconcile_telemetry(
        &WorkerTelemetryBatch {
            worker_id: 2,
            lease_term: LeaseTerm(1),
            telemetry_seq: 1,
            observed_at_ms: 100,
            free_cpu_millis: 4000,
            free_memory_mib: 8000,
            active_jobs: 0,
            draining: false,
            reclaim_notice_ms: 0,
            shard_watermarks: vec![ShardWatermark {
                shard_id: 2,
                last_applied_sequence: 7,
            }],
        },
        LeaseTerm(1),
    );
    assert_eq!(res.telemetry_shard_count(&table), 3);
    let per_shard = FleetRoom::measure(&table, &res, 1);
    assert_eq!(
        per_shard,
        FleetRoom {
            cpu_millis: 4000 / 3,
            memory_mib: 8000 / 3,
        }
    );
    // Combined across all 3 shards stays within the 50% fleet room.
    assert!(per_shard.cpu_millis * 3 <= 4000);
    assert!(per_shard.memory_mib * 3 <= 8000);

    // Explicit floor > observed shards wins.
    assert_eq!(
        FleetRoom::measure(&table, &res, 5),
        FleetRoom {
            cpu_millis: 800,
            memory_mib: 1600,
        }
    );

    // Worker 2 becomes ineligible (draining) -> shard 2 drops out cleanly.
    table.set_draining(2, true);
    table.refresh_host_eligibility(now);
    assert_eq!(res.telemetry_shard_count(&table), 2);
    assert_eq!(
        FleetRoom::measure(&table, &res, 1),
        FleetRoom {
            cpu_millis: 1000,
            memory_mib: 2000,
        }
    );

    // Worker 1 departs -> shard 1 drops out cleanly; count falls back to 1 (self).
    table.remove(1);
    res.clear_worker(1);
    assert_eq!(res.telemetry_shard_count(&table), 1);
}
