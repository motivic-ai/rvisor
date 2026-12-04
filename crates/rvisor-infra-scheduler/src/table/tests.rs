use super::*;
use rvisor_protocol::HostArch;
use std::time::{Duration, Instant};

#[test]
fn worker_row_is_exact_64_bytes_and_roundtrips() {
    assert_eq!(core::mem::size_of::<WorkerRow>(), 64);
    assert_eq!(core::mem::align_of::<WorkerRow>(), 8);
    let row = WorkerRow {
        worker_id: 42,
        lease_term: 7,
        last_telemetry_ms: 1_700_000_000_123,
        shape_class: 3,
        az_id: 101,
        vpc_id: 202,
        reclaim_notice_ms: 120_000,
        free_cpu_millis: 3500,
        free_memory_mib: 6144,
        total_cpu_millis: 4000,
        total_memory_mib: 8192,
        active_jobs: 5,
        region_id: 9,
        reclaimable: 1,
        draining: 0,
    };
    let bytes = row.to_le_bytes();
    assert_eq!(WorkerRow::from_le_bytes(bytes), row);
}

#[test]
fn worker_table_soa_layout_and_swap_remove_preserve_locality() {
    let mut table = WorkerTable::with_capacity(4);
    let exp = Instant::now() + Duration::from_secs(30);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let r1 = WorkerRow {
        worker_id: 10,
        lease_term: 1,
        shape_class: 2,
        region_id: 1,
        az_id: 100,
        vpc_id: 1000,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        total_cpu_millis: 4000,
        total_memory_mib: 8192,
        ..Default::default()
    };
    let r2 = WorkerRow {
        worker_id: 20,
        lease_term: 2,
        shape_class: 2,
        region_id: 1,
        az_id: 100,
        vpc_id: 2000,
        free_cpu_millis: 2000,
        free_memory_mib: 4096,
        total_cpu_millis: 4000,
        total_memory_mib: 8192,
        active_jobs: 3,
        reclaimable: 1,
        ..Default::default()
    };

    table.upsert(r1, meta);
    table.upsert(r2, meta);
    assert_eq!(table.len(), 2);
    assert_eq!(table.soa_byte_len(), 128);
    let soa = table.sync_soa_bytes();
    assert_eq!(soa.len(), 128);

    // Verify 20k-worker SoA size is exact (20,000 * 64 = 1,280,000 bytes).
    assert_eq!(SoaColumnOffsets::for_count(20_000).total_bytes, 1_280_000);
    assert_eq!(SoaColumnOffsets::for_count(1).worker_id % 8, 0);
    assert_eq!(SoaColumnOffsets::for_count(3).worker_id % 8, 0);

    // Remove worker 10 -> worker 20 swaps to index 0, worker 10 locality remembered!
    assert_eq!(table.remove(10), Some(r1));
    assert_eq!(table.len(), 1);
    assert_eq!(table.index_of(20), Some(0));
    assert_eq!(table.row(0), r2);
    assert_eq!(
        table.locality_of(10),
        Some(WorkerLocality {
            region_id: 1,
            az_id: 100,
            vpc_id: 1000,
        })
    );
}

#[test]
fn eligibility_dirty_survives_sync_soa_bytes_and_remembered_locality_is_bounded() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(30);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);
    let mut table = WorkerTable::with_capacity(4);
    table.upsert(
        WorkerRow {
            worker_id: 1,
            lease_term: 1,
            shape_class: 1,
            region_id: 1,
            az_id: 10,
            vpc_id: 100,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            total_cpu_millis: 4000,
            total_memory_mib: 8192,
            ..Default::default()
        },
        meta,
    );
    assert!(table.needs_eligibility_rescan(now));
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert!(!table.needs_eligibility_rescan(now));

    // Draining -> uncordon -> sync_soa_bytes WITHOUT refresh_host_eligibility must stay dirty!
    assert!(table.set_draining(1, true));
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert!(!table.needs_eligibility_rescan(now));

    assert!(table.set_draining(1, false));
    table.sync_soa_bytes();
    assert!(table.needs_eligibility_rescan(now));
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert!(!table.needs_eligibility_rescan(now));

    // Lease renewal -> sync_soa_bytes WITHOUT refresh_host_eligibility must stay dirty!
    assert!(table.set_lease_expires_at(1, now + Duration::from_secs(120)));
    table.sync_soa_bytes();
    assert!(table.needs_eligibility_rescan(now));
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert!(!table.needs_eligibility_rescan(now));

    // Telemetry snapshot -> sync_soa_bytes WITHOUT refresh_host_eligibility must stay dirty!
    assert!(table.apply_telemetry_snapshot(1, 500, 3500, 7168, 1, false, 0));
    table.sync_soa_bytes();
    assert!(table.needs_eligibility_rescan(now));
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert!(!table.needs_eligibility_rescan(now));

    // Bounded remembered_locality under ephemeral worker churn.
    let total_churn = MAX_REMEMBERED_LOCALITIES + 500;
    for i in 0..total_churn {
        let wid = 10_000 + i as u64;
        table.remember_locality(
            wid,
            WorkerLocality {
                region_id: 2,
                az_id: i as u32,
                vpc_id: i as u32,
            },
        );
    }
    assert_eq!(table.remembered_locality_len(), MAX_REMEMBERED_LOCALITIES);
    // Oldest evicted, newest retained, and live worker 1 still resolves via active columns.
    assert_eq!(table.locality_of(10_000), None);
    assert!(
        table
            .locality_of(10_000 + (total_churn as u64 - 1))
            .is_some()
    );
    assert_eq!(
        table.locality_of(1),
        Some(WorkerLocality {
            region_id: 1,
            az_id: 10,
            vpc_id: 100,
        })
    );
}
