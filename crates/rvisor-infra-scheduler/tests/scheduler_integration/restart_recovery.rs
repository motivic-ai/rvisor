use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::{JobState, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, ExitReport, HashAlgorithm, HostArch,
    HostProbe, JobCreateRequest, JobTier, LeaderTerm, RECORD_VERSION, WorkerMessage,
};

use crate::harness::{
    TempDir, default_probe, join_worker, make_create, make_image_build_create, now_unix_ms,
    read_frame, read_frame_with_hdr, send_frame, try_read_frame, wait_for_worker_count,
};

#[test]
fn untracked_image_build_exit_report_preserves_receipt_after_restart_list_placed_jobs_failure() {
    restart_and_report_exit(
        make_image_build_create([0xC7; 16], now_unix_ms() + 60_000),
        ExitReason::Exited,
        RestartFault::ListJobs,
    );
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum RestartFault {
    None,
    ListJobs,
    ListJobsAndQuery,
}

fn vivid_restart_request() -> JobCreateRequest {
    JobCreateRequest {
        runtime: rvisor_protocol::JobRuntime::Vivid,
        ..make_create([48; 16], JobTier::Spot, now_unix_ms() + 60_000)
    }
}

#[test]
fn vivid_moved_after_restart_with_reloaded_placement() {
    restart_and_report_exit(
        vivid_restart_request(),
        ExitReason::Moved,
        RestartFault::None,
    );
}

#[test]
fn vivid_moved_after_restart_with_failed_listing() {
    restart_and_report_exit(
        vivid_restart_request(),
        ExitReason::Moved,
        RestartFault::ListJobs,
    );
}

#[test]
fn image_build_moved_after_restart_with_failed_listing() {
    restart_and_report_exit(
        make_image_build_create([0xC7; 16], now_unix_ms() + 60_000),
        ExitReason::Moved,
        RestartFault::ListJobs,
    );
}

#[test]
fn vivid_moved_retries_after_failed_lookup() {
    restart_and_report_exit(
        vivid_restart_request(),
        ExitReason::Moved,
        RestartFault::ListJobsAndQuery,
    );
}

fn restart_and_report_exit(request: JobCreateRequest, reason: ExitReason, fault: RestartFault) {
    use rvisor_infra_log::rpc::{
        ControlMessage, RpcError, read_control_frame, write_control_frame,
    };
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    struct FailListJobsProxy {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        failed: Arc<AtomicUsize>,
        failed_queries: Arc<AtomicUsize>,
        accept: Option<thread::JoinHandle<()>>,
    }
    impl Drop for FailListJobsProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.accept.take() {
                let _ = h.join();
            }
        }
    }

    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let receipt = BlobId::new(tag, [0xC7; 32]);

    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(3)));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
    let upstream = log_server.local_addr();

    let probe = HostProbe {
        has_kvm: true,
        vivid: true,
        vivid_partial_restore: true,
        ..default_probe(HostArch::Arm64, false)
    };
    let sched1 =
        SchedulerServer::start(SchedulerConfig::remote("127.0.0.1:0", upstream.to_string()))
            .expect("start sched1");
    let (mut w1, join1) = join_worker(sched1.local_addr(), "restart-worker", probe.clone());
    wait_for_worker_count(&sched1, 1, Duration::from_secs(1));
    let now = now_unix_ms();

    let job_id = shared_log
        .append_create(None, request, now)
        .expect("create image build")
        .job_id;
    let item = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(item.job_id, job_id);

    // The scheduler goes first, as in a restart. A session that ends while its scheduler
    // still runs unregisters the worker from the log, and the next scheduler would then give
    // the same identity a new id, under which it could not report for the placement.
    drop(sched1);
    drop(w1);

    let fail_queries = Arc::new(AtomicBool::new(fault == RestartFault::ListJobsAndQuery));
    let fail_queries_bg = Arc::clone(&fail_queries);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let proxy_addr = listener.local_addr().expect("proxy addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let failed_bg = Arc::clone(&failed);
    let failed_queries = Arc::new(AtomicUsize::new(0));
    let failed_queries_bg = Arc::clone(&failed_queries);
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
                    let fail_queries_c = Arc::clone(&fail_queries_bg);
                    let failed_queries_c = Arc::clone(&failed_queries_bg);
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
                            if fault != RestartFault::None
                                && matches!(msg, ControlMessage::ListJobs)
                            {
                                failed_c.fetch_add(1, Ordering::AcqRel);
                                break;
                            }
                            if fail_queries_c.load(Ordering::Acquire)
                                && matches!(msg, ControlMessage::QueryJob { .. })
                            {
                                failed_queries_c.fetch_add(1, Ordering::AcqRel);
                                break;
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
    let proxy = FailListJobsProxy {
        addr: proxy_addr,
        stop,
        failed: Arc::clone(&failed),
        failed_queries,
        accept: Some(accept),
    };

    let sched2 = SchedulerServer::start(SchedulerConfig::remote(
        "127.0.0.1:0",
        proxy.addr.to_string(),
    ))
    .expect("start sched2");
    let list_failures = proxy.failed.load(Ordering::Acquire);
    assert_eq!(list_failures > 0, fault != RestartFault::None);

    let (mut w2, join2) = join_worker(sched2.local_addr(), "restart-worker", probe);
    assert_eq!(join2.worker_id, join1.worker_id);

    let report = WorkerMessage::ExitReport(ExitReport {
        record: ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: join2.worker_id,
            epoch: item.epoch,
            attempt: item.attempt,
            exit_code: 0,
            reason,
            exited_at_unix_ms: now + 200,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        lease_term: join2.lease_term,
        result: receipt,
    });
    if fault == RestartFault::ListJobsAndQuery {
        // The scheduler's log client tries a call again once after an I/O error, so the
        // lookup for this report has failed only when the proxy has dropped two of them.
        let before = proxy.failed_queries.load(Ordering::Acquire);
        send_frame(&mut w2, &report, 89);
        let deadline = Instant::now() + Duration::from_secs(10);
        while proxy.failed_queries.load(Ordering::Acquire) < before + 2 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for both lookups of the job to fail"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(try_read_frame(&mut w2, Duration::from_millis(250)), None);
        assert!(shared_log.query_job(job_id).exit.is_none());
        fail_queries.store(false, Ordering::Release);
    }
    send_frame(&mut w2, &report, 90);
    let (header, ack) = read_frame_with_hdr(&mut w2);
    assert_eq!(header.correlation_id, 90);
    assert_eq!(
        ack,
        WorkerMessage::ExitAck {
            job_id,
            attempt: item.attempt,
            epoch: item.epoch
        }
    );

    let q = shared_log.query_job(job_id);
    assert_eq!(q.state, JobState::Exited);
    if reason == ExitReason::Moved {
        let exit = q.exit.unwrap();
        assert_eq!((exit.reason, exit.exit_code), (ExitReason::Failed, -1));
        assert_eq!(q.result, None);
        assert_eq!(q.last_snapshot, None);
        assert!(!shared_log.manifest_owned(request.tenant_id, &receipt.digest));
    } else {
        assert_eq!(
            q.result,
            Some(receipt),
            "untracked image-build exit must preserve its receipt in the log"
        );
    }

    drop(w2);
    drop(sched2);
    drop(proxy);
    log_server.shutdown();
}

#[test]
fn repeat_exit_with_unusable_result_acks_for_image_build_and_untracked_sandbox() {
    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let data_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data);
    let wrong_class = BlobId::new(data_tag, [0xD3; 32]);
    let zero_digest = BlobId::new(idx_tag, [0u8; 32]);
    let valid_blob = BlobId::new(idx_tag, [0xD4; 32]);

    for remote in [false, true] {
        let tmp = TempDir::new("rvisor-sched-repeat-unusable");
        let (sched, shared_log, mut log_server) = if remote {
            let shard_log =
                ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
            let shared_log = SharedShardLog::new(shard_log);
            let log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
            let sched = SchedulerServer::start(SchedulerConfig::remote(
                "127.0.0.1:0",
                log_server.local_addr().to_string(),
            ))
            .expect("start remote scheduler");
            (sched, shared_log, Some(log_server))
        } else {
            let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
                .expect("start embedded scheduler");
            let shared_log = sched.shared_log().expect("embedded log").clone();
            (sched, shared_log, None)
        };

        let (mut w, join) = join_worker(
            sched.local_addr(),
            if remote {
                "repeat-unusable-remote"
            } else {
                "repeat-unusable-embedded"
            },
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        // 1. ImageBuild: exit recorded as Killed (None) in the log (e.g. departure sweep), then
        // worker repeats ExitReport carrying wrong-class (while still tracked) and zero-digest
        // (after eviction) -> both must be acknowledged and leave state unchanged.
        let build_job = shared_log
            .append_create(None, make_image_build_create([0xD5; 16], now + 60_000), now)
            .expect("create image build")
            .job_id;
        let build_item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch for build, got {other:?}"),
        };
        let (_, term, _) = shared_log.ping();
        let build_killed = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: build_job,
            worker_id: join.worker_id,
            epoch: build_item.epoch,
            attempt: build_item.attempt,
            exit_code: -9,
            reason: ExitReason::Killed,
            exited_at_unix_ms: now + 50,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        shared_log
            .append_exit(term, build_killed)
            .expect("record build killed");

        for (corr, bad_result) in [(100u64, wrong_class), (101u64, zero_digest)] {
            send_frame(
                &mut w,
                &WorkerMessage::ExitReport(ExitReport {
                    record: ExitRecord {
                        reason: ExitReason::Exited,
                        exit_code: 0,
                        exited_at_unix_ms: now + 60 + corr,
                        ..build_killed
                    },
                    lease_term: join.lease_term,
                    result: bad_result,
                }),
                corr,
            );
            assert_eq!(
                try_read_frame(&mut w, Duration::from_secs(2)),
                Some(WorkerMessage::ExitAck {
                    job_id: build_job,
                    attempt: build_item.attempt,
                    epoch: build_item.epoch,
                }),
                "remote={remote} corr={corr}: image-build repeat with unusable result must ack"
            );
        }
        let qb = shared_log.query_job(build_job);
        assert_eq!(qb.state, JobState::Exited);
        assert_eq!(qb.exit, Some(build_killed));
        assert_eq!(qb.result, None);

        // 2. Sandbox no longer tracked by the scheduler (already exited & evicted): repeats with
        // wrong-class, zero-digest, or unexpected valid blob are forwarded unchanged by Item 1
        // and must still deduplicate and ack rather than looping.
        let sb_req = make_create([0xD6; 16], JobTier::OnDemand, now + 60_000);
        let sb_tenant = sb_req.tenant_id;
        let sb_job = shared_log
            .append_create(None, sb_req, now)
            .expect("create sandbox")
            .job_id;
        let sb_item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch for sandbox, got {other:?}"),
        };
        let sb_killed = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: sb_job,
            worker_id: join.worker_id,
            epoch: sb_item.epoch,
            attempt: sb_item.attempt,
            exit_code: -9,
            reason: ExitReason::Killed,
            exited_at_unix_ms: now + 200,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: sb_killed,
                lease_term: join.lease_term,
                result: BlobId::ZERO,
            }),
            102,
        );
        assert_eq!(
            try_read_frame(&mut w, Duration::from_secs(2)),
            Some(WorkerMessage::ExitAck {
                job_id: sb_job,
                attempt: sb_item.attempt,
                epoch: sb_item.epoch,
            }),
            "remote={remote}: initial sandbox Killed exit must ack and evict job"
        );

        for (corr, bad_result) in [
            (103u64, wrong_class),
            (104u64, zero_digest),
            (105u64, valid_blob),
        ] {
            send_frame(
                &mut w,
                &WorkerMessage::ExitReport(ExitReport {
                    record: ExitRecord {
                        exited_at_unix_ms: now + 200 + corr,
                        ..sb_killed
                    },
                    lease_term: join.lease_term,
                    result: bad_result,
                }),
                corr,
            );
            assert_eq!(
                try_read_frame(&mut w, Duration::from_secs(2)),
                Some(WorkerMessage::ExitAck {
                    job_id: sb_job,
                    attempt: sb_item.attempt,
                    epoch: sb_item.epoch,
                }),
                "remote={remote} corr={corr}: untracked sandbox repeat with unusable result must ack"
            );
        }
        let qs = shared_log.query_job(sb_job);
        assert_eq!(qs.state, JobState::Exited);
        assert_eq!(qs.exit, Some(sb_killed));
        assert_eq!(qs.result, None);
        assert_eq!(qs.last_snapshot, None);
        assert!(!shared_log.manifest_owned(sb_tenant, &valid_blob.digest));

        drop(w);
        drop(sched);
        if let Some(ref mut srv) = log_server {
            srv.shutdown();
        }
    }
}
