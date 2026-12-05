use std::os::unix::net::UnixStream;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    Attempt, BlobId, ExitReason, ExitRecord, JobId, PlacementEpoch, RECORD_VERSION,
    RuntimeMaintenanceKind, RuntimeMaintenanceNotice,
};
use rvisor_warden_control::RuntimeControlMessage;

use crate::supervisor::{MaintenanceDelivery, SandboxControl, TerminateDelivery};
use crate::wire::{FrameRead, WardenFrameReader};

fn killed_record() -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(1, 1),
        reason: ExitReason::Killed,
        worker_id: 1,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 9,
        exited_at_unix_ms: 0,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

fn stop_after_snapshot(control: &SandboxControl, manifest: BlobId) -> bool {
    control.begin_stop(manifest) && control.finish_stop()
}

fn sample_stop_manifest() -> BlobId {
    BlobId::new(
        rvisor_protocol::BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        [0x5A; 32],
    )
}

#[test]
fn stop_after_snapshot_leaves_an_earlier_terminate_alone() {
    let control = SandboxControl::new();
    let _ = control.request_terminate(5_000);
    assert!(!stop_after_snapshot(&control, sample_stop_manifest()));
    let mut rec = killed_record();
    assert_eq!(control.finalize_exit(&mut rec), None);
    assert_eq!(rec.reason, ExitReason::Killed);
}

#[test]
fn terminate_after_stop_after_snapshot_clears_moved_rewrite() {
    let control = SandboxControl::new();
    assert!(stop_after_snapshot(&control, sample_stop_manifest()));
    assert_eq!(
        control.request_terminate(1_000),
        TerminateDelivery::Delivered
    );
    let mut rec = killed_record();
    assert_eq!(control.finalize_exit(&mut rec), None);
    assert_eq!(rec.reason, ExitReason::Killed);
}

#[test]
fn terminate_after_close_before_finalize_clears_moved_rewrite() {
    let control = SandboxControl::new();
    assert!(stop_after_snapshot(&control, sample_stop_manifest()));
    control.mark_closed();
    assert_eq!(
        control.request_terminate(1_000),
        TerminateDelivery::AlreadyGone
    );
    let mut rec = killed_record();
    assert_eq!(control.finalize_exit(&mut rec), None);
    assert_eq!(rec.reason, ExitReason::Killed);
}

#[test]
fn force_fence_kill_after_stop_after_snapshot_clears_moved_rewrite() {
    let control = SandboxControl::new();
    assert!(stop_after_snapshot(&control, sample_stop_manifest()));
    control.mark_force_fence_killed();
    let mut rec = killed_record();
    assert_eq!(control.finalize_exit(&mut rec), None);
    assert_eq!(rec.reason, ExitReason::Killed);

    let control = SandboxControl::new();
    assert!(stop_after_snapshot(&control, sample_stop_manifest()));
    control.mark_closed();
    control.mark_force_fence_killed();
    let mut rec = killed_record();
    assert_eq!(control.finalize_exit(&mut rec), None);
    assert_eq!(rec.reason, ExitReason::Killed);
}

#[test]
fn a_stop_whose_warden_ended_by_itself_while_the_commit_was_published_keeps_its_manifest() {
    let manifest = sample_stop_manifest();
    let control = SandboxControl::new();
    assert!(control.begin_stop(manifest));
    control.mark_closed();
    assert!(control.finish_stop());
    let mut rec = ExitRecord {
        reason: ExitReason::Moved,
        ..killed_record()
    };
    assert_eq!(control.finalize_exit(&mut rec), Some(manifest));
    assert_eq!(rec.reason, ExitReason::Moved);
}

#[test]
fn the_exit_of_a_stop_is_not_recorded_while_its_commit_is_published() {
    let control = Arc::new(SandboxControl::new());
    assert!(control.begin_stop(sample_stop_manifest()));
    control.mark_closed();
    let (tx, rx) = mpsc::channel();
    let waiter = {
        let control = Arc::clone(&control);
        thread::spawn(move || {
            control.wait_stop_published();
            tx.send(()).unwrap();
        })
    };
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert!(control.finish_stop());
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    waiter.join().unwrap();
}

#[test]
fn a_terminate_or_a_fence_while_the_commit_is_published_takes_the_exit() {
    for (fence, closed) in [(false, false), (false, true), (true, false), (true, true)] {
        let control = Arc::new(SandboxControl::new());
        assert!(control.begin_stop(sample_stop_manifest()));
        if closed {
            control.mark_closed();
        }
        let (tx, rx) = mpsc::channel();
        let waiter = {
            let control = Arc::clone(&control);
            thread::spawn(move || {
                control.wait_stop_published();
                tx.send(()).unwrap();
            })
        };
        if fence {
            control.mark_force_fence_killed();
        } else {
            let _ = control.request_terminate(1_000);
        }
        rx.recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("exit still held: fence={fence} closed={closed}"));
        waiter.join().unwrap();
        assert!(!control.finish_stop(), "fence={fence} closed={closed}");
        // The warden's own record of a stopped sandbox it ended says `Moved`.
        for reason in [ExitReason::Moved, ExitReason::Killed] {
            let mut rec = ExitRecord {
                reason,
                ..killed_record()
            };
            assert_eq!(control.finalize_exit(&mut rec), None);
            assert_eq!(
                rec.reason,
                ExitReason::Killed,
                "fence={fence} closed={closed}"
            );
        }
    }
}

#[test]
fn terminate_after_finalize_returns_already_gone() {
    let manifest = sample_stop_manifest();
    let control = SandboxControl::new();
    assert!(stop_after_snapshot(&control, manifest));
    let mut rec = killed_record();
    assert_eq!(control.finalize_exit(&mut rec), Some(manifest));
    assert_eq!(rec.reason, ExitReason::Moved);
    assert_eq!(
        control.request_terminate(1_000),
        TerminateDelivery::AlreadyGone
    );
}

#[test]
fn abandoned_stop_records_the_late_exit_as_killed() {
    let manifest = sample_stop_manifest();
    let control = SandboxControl::new();
    assert!(stop_after_snapshot(&control, manifest));
    assert_eq!(control.abandon_stop(Duration::from_millis(1)), None);
    let mut rec = killed_record();
    assert_eq!(control.finalize_exit(&mut rec), None);
    assert_eq!(rec.reason, ExitReason::Killed);

    let control = SandboxControl::new();
    assert!(stop_after_snapshot(&control, manifest));
    let mut rec = killed_record();
    assert_eq!(control.finalize_exit(&mut rec), Some(manifest));
    control.mark_exited(rec.reason);
    assert_eq!(
        control.abandon_stop(Duration::from_millis(1)),
        Some(ExitReason::Moved)
    );
}

#[test]
fn moved_exit_without_committed_stop_carries_no_manifest() {
    let control = SandboxControl::new();
    let mut rec = ExitRecord {
        reason: ExitReason::Moved,
        ..killed_record()
    };
    assert_eq!(control.finalize_exit(&mut rec), None);
    assert_eq!(rec.reason, ExitReason::Moved);

    // Non-kill exit (e.g. guest Exited on its own during stop) does not get manifest.
    let control = SandboxControl::new();
    assert!(stop_after_snapshot(&control, sample_stop_manifest()));
    let mut rec = ExitRecord {
        reason: ExitReason::Exited,
        exit_code: 0,
        ..killed_record()
    };
    assert_eq!(control.finalize_exit(&mut rec), None);
    assert_eq!(rec.reason, ExitReason::Exited);
}

#[test]
fn notify_maintenance_delivers_frame_tracks_acks_and_handles_closed_control() {
    let (worker_end, mut warden_end) = UnixStream::pair().expect("unix stream pair");
    let control = SandboxControl::with_stream(worker_end);
    let notice = RuntimeMaintenanceNotice {
        id: "quota-1-1".into(),
        kind: RuntimeMaintenanceKind::Terminate,
        grace_ms: 5_000,
        reason: Some("quota_exhausted".into()),
    };

    assert_eq!(
        control.notify_maintenance(notice.clone()),
        MaintenanceDelivery::Delivered
    );

    let _ = warden_end.set_read_timeout(Some(Duration::from_secs(2)));
    let mut reader = WardenFrameReader::new();
    match reader
        .read_once(&mut warden_end)
        .expect("read warden frame")
    {
        FrameRead::Frame(_, RuntimeControlMessage::NotifyMaintenance(got)) => {
            assert_eq!(got, notice);
        }
        other => panic!("expected NotifyMaintenance frame, got {other:?}"),
    }

    assert_eq!(control.maintenance_acks(), 0);
    control.note_maintenance_ack();
    control.note_maintenance_ack();
    assert_eq!(control.maintenance_acks(), 2);

    // Invalid token fails validation without touching the socket.
    let bad = RuntimeMaintenanceNotice {
        id: "bad id".into(),
        kind: RuntimeMaintenanceKind::Terminate,
        grace_ms: 1_000,
        reason: None,
    };
    assert_eq!(control.notify_maintenance(bad), MaintenanceDelivery::Failed);

    // Closed control handle returns AlreadyGone.
    control.mark_closed();
    assert_eq!(
        control.notify_maintenance(notice.clone()),
        MaintenanceDelivery::AlreadyGone
    );

    // Unattached (no write stream) but open control handle returns Failed.
    let unattached = SandboxControl::new();
    assert_eq!(
        unattached.notify_maintenance(notice),
        MaintenanceDelivery::Failed
    );
}
