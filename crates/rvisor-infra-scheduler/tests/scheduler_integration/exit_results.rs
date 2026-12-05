use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use rvisor_infra_log::{JobState, LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{CancelPlacementOutcome, SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, CancelResponse, CancelStatus, ExitReason, ExitRecord, ExitReport,
    HashAlgorithm, HostArch, JobTier, LeaderTerm, RECORD_VERSION, WorkerMessage,
};

use crate::harness::{
    TempDir, default_probe, join_worker, make_create, make_image_build_create, now_unix_ms,
    read_frame, read_frame_with_hdr, send_frame, try_read_frame, wait_for_worker_count,
};

#[test]
fn exit_report_result_recorded_on_non_zero_and_skipped_on_zero_in_embedded_and_remote_modes() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let result_blob = BlobId::new(tag, [0x9A; 32]);

    // 1. Embedded log mode: non-zero result is recorded before exit + ack; zero result records nothing.
    {
        let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
            .expect("start embedded scheduler");
        let shared_log = sched.shared_log().expect("embedded log").clone();
        let (mut w, join) = join_worker(
            sched.local_addr(),
            "result-worker-embedded",
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        // Job A: non-zero result on ImageBuild.
        let job_a = shared_log
            .append_create(None, make_image_build_create([0xA1; 16], now + 60_000), now)
            .expect("create job_a")
            .job_id;
        let item_a = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch for job_a, got {other:?}"),
        };
        assert_eq!(item_a.job_id, job_a);

        let report_a = ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job_a,
                worker_id: join.worker_id,
                epoch: item_a.epoch,
                attempt: item_a.attempt,
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: now + 100,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join.lease_term,
            result: result_blob,
        };
        send_frame(&mut w, &WorkerMessage::ExitReport(report_a), 10);
        match read_frame(&mut w) {
            WorkerMessage::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
                assert_eq!(job_id, job_a);
                assert_eq!(attempt, item_a.attempt);
                assert_eq!(epoch, item_a.epoch);
            }
            other => panic!("expected ExitAck for job_a, got {other:?}"),
        }
        let qa = shared_log.query_job(job_a);
        assert_eq!(qa.state, JobState::Exited);
        assert_eq!(qa.result, Some(result_blob));
        assert!(
            shared_log
                .live_job_roots()
                .iter()
                .any(|r| r.job_id == job_a && r.result_blob == Some(result_blob))
        );

        // Idempotent retry of the same ExitReport succeeds and acks again.
        send_frame(&mut w, &WorkerMessage::ExitReport(report_a), 11);
        match read_frame(&mut w) {
            WorkerMessage::ExitAck { job_id, .. } => assert_eq!(job_id, job_a),
            other => panic!("expected ExitAck on retry for job_a, got {other:?}"),
        }

        // Job B: zero result takes existing path and leaves result as None.
        let job_b = shared_log
            .append_create(
                None,
                make_create([0xA2; 16], JobTier::OnDemand, now + 60_000),
                now,
            )
            .expect("create job_b")
            .job_id;
        let item_b = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch for job_b, got {other:?}"),
        };
        assert_eq!(item_b.job_id, job_b);

        let report_b = ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job_b,
                worker_id: join.worker_id,
                epoch: item_b.epoch,
                attempt: item_b.attempt,
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: now + 200,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join.lease_term,
            result: BlobId::ZERO,
        };
        send_frame(&mut w, &WorkerMessage::ExitReport(report_b), 12);
        match read_frame(&mut w) {
            WorkerMessage::ExitAck { job_id, .. } => assert_eq!(job_id, job_b),
            other => panic!("expected ExitAck for job_b, got {other:?}"),
        }
        let qb = shared_log.query_job(job_b);
        assert_eq!(qb.state, JobState::Exited);
        assert_eq!(qb.result, None);
    }

    // 2. Remote log mode: non-zero result flows over LogClient::append_exit_with_result.
    {
        let tmp = TempDir::new("rvisor-sched-remote-result");
        let shard_log =
            ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
        let shared_log = SharedShardLog::new(shard_log);
        let mut log_server = LogServer::bind("127.0.0.1:0", shared_log).expect("bind LogServer");
        let log_addr = log_server.local_addr();

        let sched =
            SchedulerServer::start(SchedulerConfig::remote("127.0.0.1:0", log_addr.to_string()))
                .expect("start remote scheduler");
        let (mut w, join) = join_worker(
            sched.local_addr(),
            "result-worker-remote",
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));

        let mut client = LogClient::connect(log_addr, Duration::from_secs(5)).expect("log client");
        let now = now_unix_ms();
        let job_r = client
            .append_create(
                Some(LeaderTerm(3)),
                make_image_build_create([0xA3; 16], now + 60_000),
                now,
            )
            .unwrap()
            .unwrap()
            .job_id;
        let item_r = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch for job_r, got {other:?}"),
        };
        assert_eq!(item_r.job_id, job_r);

        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: job_r,
                    worker_id: join.worker_id,
                    epoch: item_r.epoch,
                    attempt: item_r.attempt,
                    exit_code: 0,
                    reason: ExitReason::Exited,
                    exited_at_unix_ms: now + 100,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: result_blob,
            }),
            20,
        );
        match read_frame(&mut w) {
            WorkerMessage::ExitAck { job_id, .. } => assert_eq!(job_id, job_r),
            other => panic!("expected ExitAck for remote job_r, got {other:?}"),
        }
        let qr = client.query_job(job_r).expect("query remote job_r");
        assert_eq!(qr.state, JobState::Exited);
        assert_eq!(qr.result, Some(result_blob));

        drop(client);
        drop(w);
        drop(sched);
        log_server.shutdown();
    }
}

#[test]
fn stale_exit_report_with_result_does_not_poison_current_placement_result() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let r_stale = BlobId::new(tag, [0x91; 32]);
    let r_current = BlobId::new(tag, [0x92; 32]);

    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w_old, join_old) = join_worker(
        sched.local_addr(),
        "stale-result-worker-a",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(None, make_image_build_create([0xA5; 16], now + 60_000), now)
        .expect("create job")
        .job_id;
    let item_old = match read_frame(&mut w_old) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch on worker A, got {other:?}"),
    };
    assert_eq!(item_old.job_id, job_id);

    // Worker B joins and Worker A accepts cancel_placement so the job re-places onto worker B
    // at a higher epoch while worker A still holds the stale attempt.
    let (mut w_cur, join_cur) = join_worker(
        sched.local_addr(),
        "stale-result-worker-b",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    let mut w_old_cancel = w_old.try_clone().expect("clone w_old");
    let responder = thread::spawn(move || {
        let (hdr, msg) = read_frame_with_hdr(&mut w_old_cancel);
        match msg {
            WorkerMessage::CancelRequest(req) => {
                send_frame(
                    &mut w_old_cancel,
                    &WorkerMessage::CancelResponse(CancelResponse {
                        request_id: req.request_id,
                        attempt: req.attempt,
                        status: CancelStatus::Cancelled,
                    }),
                    hdr.correlation_id,
                );
            }
            other => panic!("expected CancelRequest on worker A, got {other:?}"),
        }
    });
    let cancel_res = sched
        .cancel_placement(job_id, Duration::from_secs(2))
        .expect("cancel placement");
    responder.join().unwrap();
    assert_eq!(cancel_res, CancelPlacementOutcome::CancelledAndRequeued);
    let item_cur = match read_frame(&mut w_cur) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected re-placed SpawnBatch on worker B, got {other:?}"),
    };
    assert_eq!(item_cur.job_id, job_id);
    assert!(item_cur.epoch > item_old.epoch);

    // Worker A returns and sends its stale ExitReport carrying r_stale: acked without poisoning.
    drop(w_old);
    let (mut w_old_rejoin, join_old_rejoin) = join_worker(
        sched.local_addr(),
        "stale-result-worker-a",
        default_probe(HostArch::Arm64, false),
    );
    assert_eq!(join_old_rejoin.worker_id, join_old.worker_id);

    send_frame(
        &mut w_old_rejoin,
        &WorkerMessage::ExitReport(ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: join_old.worker_id,
                epoch: item_old.epoch,
                attempt: item_old.attempt,
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: now + 300,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join_old_rejoin.lease_term,
            result: r_stale,
        }),
        40,
    );
    assert_eq!(
        read_frame(&mut w_old_rejoin),
        WorkerMessage::ExitAck {
            job_id,
            attempt: item_old.attempt,
            epoch: item_old.epoch,
        }
    );
    let mid = shared_log.query_job(job_id);
    assert_eq!(mid.state, JobState::Placed);
    assert_eq!(mid.result, None);

    // Current placement exits with r_current: recorded with r_current and acknowledged.
    send_frame(
        &mut w_cur,
        &WorkerMessage::ExitReport(ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: join_cur.worker_id,
                epoch: item_cur.epoch,
                attempt: item_cur.attempt,
                exit_code: 0,
                reason: ExitReason::Exited,
                exited_at_unix_ms: now + 400,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join_cur.lease_term,
            result: r_current,
        }),
        41,
    );
    assert_eq!(
        read_frame(&mut w_cur),
        WorkerMessage::ExitAck {
            job_id,
            attempt: item_cur.attempt,
            epoch: item_cur.epoch,
        }
    );
    let done = shared_log.query_job(job_id);
    assert_eq!(done.state, JobState::Exited);
    assert_eq!(done.result, Some(r_current));
}

#[test]
fn exit_report_with_failing_append_exit_neither_records_result_nor_acks_until_retry() {
    use rvisor_infra_log::rpc::{
        ControlMessage, RpcError, read_control_frame, write_control_frame,
    };
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    struct FailFirstExitProxy {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        failed: Arc<AtomicUsize>,
        accept: Option<thread::JoinHandle<()>>,
    }
    impl Drop for FailFirstExitProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.accept.take() {
                let _ = h.join();
            }
        }
    }

    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let result_blob = BlobId::new(tag, [0x9B; 32]);

    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
    let upstream = log_server.local_addr();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let proxy_addr = listener.local_addr().expect("proxy addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let failed_bg = Arc::clone(&failed);
    let accept = thread::spawn(move || {
        let mut conns = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let _ = client.set_read_timeout(Some(Duration::from_millis(100)));
                    let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
                    let stop_c = Arc::clone(&stop_bg);
                    let failed_c = Arc::clone(&failed_bg);
                    conns.push(thread::spawn(move || {
                        let Ok(mut backend) = TcpStream::connect(upstream) else {
                            return;
                        };
                        let _ = backend.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = backend.set_write_timeout(Some(Duration::from_secs(5)));
                        while !stop_c.load(Ordering::Acquire) {
                            let (hdr, msg) = match read_control_frame(&mut client) {
                                Ok(v) => v,
                                Err(RpcError::Io(e))
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                                    ) =>
                                {
                                    continue;
                                }
                                Err(_) => break,
                            };
                            if matches!(msg, ControlMessage::AppendExit { .. })
                                && failed_c.fetch_add(1, Ordering::AcqRel) == 0
                            {
                                let err = ControlMessage::AppendExitReply {
                                    outcome: None,
                                    error: Some("simulated log failure".into()),
                                };
                                let _ = write_control_frame(&mut client, hdr.correlation_id, &err);
                                continue;
                            }
                            if write_control_frame(&mut backend, hdr.correlation_id, &msg).is_err()
                            {
                                break;
                            }
                            let Ok((rhdr, reply)) = read_control_frame(&mut backend) else {
                                break;
                            };
                            if write_control_frame(&mut client, rhdr.correlation_id, &reply)
                                .is_err()
                            {
                                break;
                            }
                        }
                    }));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        for h in conns {
            let _ = h.join();
        }
    });
    let proxy = FailFirstExitProxy {
        addr: proxy_addr,
        stop,
        failed,
        accept: Some(accept),
    };

    let sched = SchedulerServer::start(SchedulerConfig::remote(
        "127.0.0.1:0",
        proxy.addr.to_string(),
    ))
    .expect("start scheduler");

    let (mut w, join) = join_worker(
        sched.local_addr(),
        "result-fail-worker",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(None, make_image_build_create([0xA4; 16], now + 60_000), now)
        .expect("create job")
        .job_id;
    let item = match read_frame(&mut w) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(item.job_id, job_id);

    let report = ExitReport {
        record: ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: join.worker_id,
            epoch: item.epoch,
            attempt: item.attempt,
            exit_code: 0,
            reason: ExitReason::Exited,
            exited_at_unix_ms: now + 100,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        lease_term: join.lease_term,
        result: result_blob,
    };

    // With AppendExit failing, scheduler must NOT record exit/result and must NOT send ExitAck.
    send_frame(&mut w, &WorkerMessage::ExitReport(report), 30);
    assert!(
        try_read_frame(&mut w, Duration::from_millis(150)).is_none(),
        "ExitAck must not be sent when AppendExit fails"
    );
    assert_eq!(proxy.failed.load(Ordering::Acquire), 1);
    let q_before = shared_log.query_job(job_id);
    assert_ne!(q_before.state, JobState::Exited);
    assert_eq!(q_before.exit, None);
    assert_eq!(q_before.result, None);

    // Retrying the same ExitReport succeeds, records exit+result, and receives ExitAck.
    send_frame(&mut w, &WorkerMessage::ExitReport(report), 31);
    match read_frame(&mut w) {
        WorkerMessage::ExitAck {
            job_id: ack_job,
            attempt,
            epoch,
        } => {
            assert_eq!(ack_job, job_id);
            assert_eq!(attempt, item.attempt);
            assert_eq!(epoch, item.epoch);
        }
        other => panic!("expected ExitAck on retry, got {other:?}"),
    }
    let q_after = shared_log.query_job(job_id);
    assert_eq!(q_after.state, JobState::Exited);
    assert!(q_after.exit.is_some());
    assert_eq!(q_after.result, Some(result_blob));

    drop(w);
    drop(sched);
    drop(proxy);
    log_server.shutdown();
}
