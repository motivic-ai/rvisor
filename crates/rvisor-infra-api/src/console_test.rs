use rvisor_protocol::{Attempt, ExitReason, RECORD_VERSION};

use super::*;

fn exit_record(worker_id: u64, epoch: u64) -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(0, 1),
        reason: ExitReason::Exited,
        worker_id,
        epoch: PlacementEpoch(epoch),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 0,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

#[test]
fn placement_from_exit_rejects_zero_worker_or_epoch() {
    assert!(placement_from_exit(exit_record(0, 2)).is_none());
    assert!(placement_from_exit(exit_record(42, 0)).is_none());
    assert!(placement_from_exit(exit_record(0, 0)).is_none());

    let placement = placement_from_exit(exit_record(42, 2)).expect("valid exit placement");
    assert_eq!(placement.job_id, JobId::new(0, 1));
    assert_eq!(placement.worker_id, 42);
    assert_eq!(placement.epoch, PlacementEpoch(2));
    assert_eq!(placement.attempt, Attempt(1));
}
