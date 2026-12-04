use std::io::{ErrorKind, Read};
use std::os::unix::net::UnixListener;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobId, DrainRequest, ExitReason, JobId, LeaderTerm, PlacementEpoch, SnapshotMode,
    SnapshotParts, SnapshotRequest, SnapshotStatus, TerminateRequest, TerminateStatus,
    WorkerMessage,
};

use crate::harness::{
    new_temp_dir, read_worker_frame, send_inbound, spawn_and_join_worker, spawn_job,
    write_fake_warden_launcher, write_worker_msg,
};

/// Window 1: TerminateRequest arrives AFTER `stop_after_snapshot()` armed the
/// `Moved` rewrite and BEFORE `finalize_exit()` runs. The exit must be recorded
/// as `ExitReason::Killed`, and the `Stop` snapshot must return `AlreadyExited`.
#[test]
fn terminate_during_in_flight_stop_prevents_moved_exit() {
    let tmp = new_temp_dir("rvisor-stop-term-w1");
    let rendezvous_path = tmp.path().join("rendezvous.sock");
    let rendezvous = UnixListener::bind(&rendezvous_path).expect("bind rendezvous");
    rendezvous.set_nonblocking(true).unwrap();

    let launcher = write_fake_warden_launcher(
        tmp.path(),
        "pause_after_first_terminate",
        Some(&rendezvous_path),
    );
    let (_child, mut cp_stream, listen_addr, lease_term) = spawn_and_join_worker(&tmp, &launcher);

    let job_id = JobId::new(1, 1);
    spawn_job(&mut cp_stream, lease_term, job_id);

    // 1. Start SnapshotMode::Stop on an inbound connection.
    let stop_handle = thread::spawn(move || {
        send_inbound(
            listen_addr,
            &WorkerMessage::SnapshotRequest(SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term,
                job_id,
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            20,
        )
    });

    // 2. Wait deterministically until the fake warden has received the first
    //    Terminate(grace=0) sent by `stop_after_snapshot()`.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match rendezvous.accept() {
            Ok((mut s, _)) => {
                let mut b = [0u8; 1];
                s.read_exact(&mut b).expect("read rendezvous byte");
                break;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("fake warden did not reach stop_after_snapshot: {e}"),
        }
    }

    // 3. Deliver a racing TerminateRequest while the stop is in flight.
    let term_resp = send_inbound(
        listen_addr,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term,
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        21,
    );
    match term_resp {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.job_id, job_id);
            assert_eq!(r.status, TerminateStatus::Delivered);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }

    // 4. The Stop snapshot must see the racing terminate and report AlreadyExited.
    let stop_resp = stop_handle.join().expect("stop thread");
    match stop_resp {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.job_id, job_id);
            assert_eq!(
                r.status,
                SnapshotStatus::AlreadyExited,
                "Stop must not commit when a racing Terminate wins: {r:?}"
            );
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    }

    // 5. The ExitReport emitted to the control plane must be Killed, never Moved.
    let (hdr, exit_msg) = read_worker_frame(&mut cp_stream);
    match exit_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, job_id);
            assert_eq!(
                rep.record.reason,
                ExitReason::Killed,
                "ExitReport must be Killed, not Moved"
            );
            write_worker_msg(
                &mut cp_stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
        }
        other => panic!("expected ExitReport, got {other:?}"),
    }
}

/// Window 2: TerminateRequest arrives AFTER `finalize_exit()` already committed
/// `ExitReason::Moved` into `exit_outbox`, while `ExitReport(Moved)` is still
/// unacknowledged (and possibly already in flight to the scheduler).
///
/// Verifies that:
/// 1. The worker rewrites the outbox entry from `Moved` to `Killed` and emits
///    `ExitReport(Killed)` with a higher correlation ID.
/// 2. A stale `ExitAck` echoing the earlier `Moved` correlation ID is ignored
///    and does NOT drop the `Killed` entry or unblock the inbound terminate.
/// 3. Once the `ExitAck` for the `Killed` report arrives, the outbox clears and
///    the inbound `TerminateRequest` returns `AlreadyExited`.
#[test]
fn terminate_while_moved_exit_in_outbox_rewrites_to_killed_and_ignores_stale_ack() {
    let tmp = new_temp_dir("rvisor-stop-term-w2");
    let launcher = write_fake_warden_launcher(tmp.path(), "immediate", None);
    let (_child, mut cp_stream, listen_addr, lease_term) = spawn_and_join_worker(&tmp, &launcher);

    let job_id = JobId::new(1, 2);
    spawn_job(&mut cp_stream, lease_term, job_id);

    // 1. Run SnapshotMode::Stop to completion on the worker (commits Moved to exit_outbox).
    let stop_resp = send_inbound(
        listen_addr,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term,
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        30,
    );
    let committed_manifest = match stop_resp {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.status, SnapshotStatus::Committed, "stop failed: {r:?}");
            assert!(!r.manifest.is_zero());
            r.manifest
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    };

    // 2. Receive the initial ExitReport(Moved) on the control plane, and intentionally
    //    withhold ExitAck so the entry remains unacknowledged in `exit_outbox`.
    let (moved_hdr, first_exit) = read_worker_frame(&mut cp_stream);
    let moved_rec = match first_exit {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, job_id);
            assert_eq!(rep.record.reason, ExitReason::Moved);
            assert_eq!(
                rep.result, committed_manifest,
                "Moved ExitReport must carry the committed stop manifest"
            );
            rep.record
        }
        other => panic!("expected ExitReport(Moved), got {other:?}"),
    };

    // 3. Send an inbound TerminateRequest while `Moved` is still unacked in `exit_outbox`.
    let (term_tx, term_rx) = mpsc::channel();
    let term_handle = thread::spawn(move || {
        let resp = send_inbound(
            listen_addr,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term,
                job_id,
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            31,
        );
        let _ = term_tx.send(resp);
    });

    // 4. Read ExitReports until we observe the rewritten ExitReason::Killed (skipping
    //    any periodic retry of Moved that may have raced before the rewrite).
    let killed_hdr = loop {
        let (hdr, msg) = read_worker_frame(&mut cp_stream);
        match msg {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job_id => {
                if rep.record.reason == ExitReason::Killed {
                    assert!(
                        hdr.correlation_id > moved_hdr.correlation_id,
                        "rewritten Killed ExitReport must have strictly newer correlation_id"
                    );
                    assert_eq!(
                        rep.result,
                        BlobId::ZERO,
                        "rewritten Killed ExitReport must clear the stop manifest result"
                    );
                    break hdr;
                }
            }
            other => panic!("unexpected frame while waiting for rewritten ExitReport: {other:?}"),
        }
    };

    // 5. Send a STALE ExitAck with `moved_hdr.correlation_id` (simulating an in-flight
    //    ack for the earlier Moved report). The worker MUST ignore it!
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::ExitAck {
            job_id: moved_rec.job_id,
            attempt: moved_rec.attempt,
            epoch: moved_rec.epoch,
        },
        moved_hdr.correlation_id,
    );

    // Confirm via DrainRequest (synchronously processed on the CP loop after the stale
    // ExitAck) that `pending_exits` is still 1 and the inbound terminate is still waiting.
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term,
            deadline_ms: 5_000,
        }),
        32,
    );
    loop {
        let (_, msg) = read_worker_frame(&mut cp_stream);
        match msg {
            WorkerMessage::DrainResponse(d) => {
                assert!(d.accepted);
                assert_eq!(
                    d.pending_exits, 1,
                    "stale ExitAck for Moved must NOT retire the rewritten Killed outbox entry"
                );
                break;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame while awaiting DrainResponse: {other:?}"),
        }
    }
    assert!(
        matches!(term_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "inbound TerminateRequest must stay blocked until Killed ExitReport is acknowledged"
    );

    // 6. Now send the FRESH ExitAck matching `killed_hdr.correlation_id`.
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::ExitAck {
            job_id: moved_rec.job_id,
            attempt: moved_rec.attempt,
            epoch: moved_rec.epoch,
        },
        killed_hdr.correlation_id,
    );

    // Inbound TerminateRequest must now unblock and return AlreadyExited.
    let term_resp = term_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("inbound TerminateRequest did not unblock after Killed ExitAck");
    term_handle.join().expect("terminate thread");
    match term_resp {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.job_id, job_id);
            assert_eq!(r.status, TerminateStatus::AlreadyExited);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }

    // Final DrainRequest confirms the outbox is now empty.
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term,
            deadline_ms: 5_000,
        }),
        33,
    );
    loop {
        let (_, msg) = read_worker_frame(&mut cp_stream);
        match msg {
            WorkerMessage::DrainResponse(d) => {
                assert_eq!(d.pending_exits, 0);
                break;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame while awaiting final DrainResponse: {other:?}"),
        }
    }
}

/// A stopped job's durable exit outbox entry must preserve the committed stop
/// manifest in `ExitReport::result` across a worker process restart (journal
/// replay) between snapshot commit and `ExitAck`.
#[test]
fn stopped_job_exit_outbox_carries_manifest_across_worker_restart() {
    let tmp = new_temp_dir("rvisor-stop-manifest-restart");
    let launcher = write_fake_warden_launcher(tmp.path(), "immediate", None);

    // 1. Start worker #1, spawn a sandbox, and run SnapshotMode::Stop.
    let (mut child1, mut cp_stream1, listen_addr1, lease_term1) =
        spawn_and_join_worker(&tmp, &launcher);
    let job_id = JobId::new(1, 3);
    spawn_job(&mut cp_stream1, lease_term1, job_id);

    let stop_resp = send_inbound(
        listen_addr1,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: lease_term1,
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        40,
    );
    let committed_manifest = match stop_resp {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.status, SnapshotStatus::Committed, "stop failed: {r:?}");
            assert!(!r.manifest.is_zero());
            r.manifest
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    };

    // Receive the first ExitReport(Moved) carrying the stop manifest, then
    // intentionally withhold ExitAck and crash worker #1.
    let (_, first_exit) = read_worker_frame(&mut cp_stream1);
    match first_exit {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, job_id);
            assert_eq!(rep.record.reason, ExitReason::Moved);
            assert_eq!(rep.result, committed_manifest);
        }
        other => panic!("expected ExitReport(Moved) before restart, got {other:?}"),
    }
    child1.kill_and_reap();
    drop(cp_stream1);

    // 2. Restart worker #2 on the SAME journal-dir and blob-dir. It must replay
    //    the unacknowledged exit outbox entry with the exact same stop manifest.
    let (_child2, mut cp_stream2, _listen_addr2, _lease_term2) =
        spawn_and_join_worker(&tmp, &launcher);

    let (replayed_hdr, replayed_msg) = read_worker_frame(&mut cp_stream2);
    match replayed_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, job_id);
            assert_eq!(rep.record.attempt, Attempt(1));
            assert_eq!(rep.record.epoch, PlacementEpoch(1));
            assert_eq!(rep.record.reason, ExitReason::Moved);
            assert_eq!(
                rep.result, committed_manifest,
                "replayed ExitReport after worker restart must carry the committed stop manifest"
            );
            write_worker_msg(
                &mut cp_stream2,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                replayed_hdr.correlation_id,
            );
        }
        other => panic!("expected replayed ExitReport(Moved) after restart, got {other:?}"),
    }
}
