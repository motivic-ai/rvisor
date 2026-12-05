use std::time::Duration;

use rvisor_infra_log::{JobState, LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord, ExitReport,
    HashAlgorithm, HostArch, JobTier, LeaderTerm, PreemptionOutcome, RECORD_VERSION, WorkerMessage,
};

use crate::harness::{
    TempDir, default_probe, join_worker, make_create, make_image_build_create, now_unix_ms,
    read_frame, send_frame, try_read_frame, wait_for_worker_count,
};

#[test]
fn sandbox_moved_exit_report_with_stop_manifest_records_owner_and_last_snapshot() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m2 = BlobId::new(tag, [0x9C; 32]);

    // 1. Embedded log mode.
    {
        let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
            .expect("start embedded scheduler");
        let shared_log = sched.shared_log().expect("embedded log").clone();
        let (mut w, join) = join_worker(
            sched.local_addr(),
            "stop-manifest-worker-embedded",
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        let req = make_create([0xA6; 16], JobTier::OnDemand, now + 60_000);
        let tenant_id = req.tenant_id;
        let job_id = shared_log
            .append_create(None, req, now)
            .expect("create sandbox")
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
                reason: ExitReason::Moved,
                exited_at_unix_ms: now + 100,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join.lease_term,
            result: m2,
        };
        send_frame(&mut w, &WorkerMessage::ExitReport(report), 50);
        assert_eq!(
            read_frame(&mut w),
            WorkerMessage::ExitAck {
                job_id,
                attempt: item.attempt,
                epoch: item.epoch,
            }
        );

        let q = shared_log.query_job(job_id);
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
        assert_eq!(q.last_snapshot, Some(m2.digest));
        assert_eq!(q.last_snapshot_incarnation, 1);
        assert_eq!(q.result, None);
        assert!(shared_log.manifest_owned(tenant_id, &m2.digest));

        // Duplicate retry of the same Moved ExitReport still gets ExitAck.
        send_frame(&mut w, &WorkerMessage::ExitReport(report), 51);
        assert_eq!(
            read_frame(&mut w),
            WorkerMessage::ExitAck {
                job_id,
                attempt: item.attempt,
                epoch: item.epoch,
            }
        );
    }

    // 2. Remote log mode.
    {
        let tmp = TempDir::new("rvisor-sched-remote-stop-manifest");
        let shard_log =
            ShardLog::open(tmp.0.join("log"), 0, LeaderTerm(3)).expect("open shard log");
        let shared_log = SharedShardLog::new(shard_log);
        let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log");
        let log_addr = log_server.local_addr();

        let sched =
            SchedulerServer::start(SchedulerConfig::remote("127.0.0.1:0", log_addr.to_string()))
                .expect("start remote scheduler");
        let (mut w, join) = join_worker(
            sched.local_addr(),
            "stop-manifest-worker-remote",
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));

        let mut client = LogClient::connect(log_addr, Duration::from_secs(5)).expect("log client");
        let now = now_unix_ms();
        let req = make_create([0xA7; 16], JobTier::OnDemand, now + 60_000);
        let tenant_id = req.tenant_id;
        let job_id = client
            .append_create(Some(LeaderTerm(3)), req, now)
            .unwrap()
            .unwrap()
            .job_id;
        let item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch, got {other:?}"),
        };

        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item.epoch,
                    attempt: item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 100,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: m2,
            }),
            52,
        );
        assert_eq!(
            read_frame(&mut w),
            WorkerMessage::ExitAck {
                job_id,
                attempt: item.attempt,
                epoch: item.epoch,
            }
        );

        let q = client.query_job(job_id).expect("query remote job");
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
        assert_eq!(q.last_snapshot, Some(m2.digest));
        assert_eq!(q.last_snapshot_incarnation, 1);
        assert_eq!(q.result, None);
        assert!(shared_log.manifest_owned(tenant_id, &m2.digest));

        drop(client);
        drop(w);
        drop(sched);
        log_server.shutdown();
    }
}

#[test]
fn sandbox_exit_after_api_stop_and_manifest_delete_acks_without_resurrecting_manifest() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m2 = BlobId::new(tag, [0x9D; 32]);

    for remote in [false, true] {
        let tmp = TempDir::new("rvisor-sched-stop-del-race");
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
                "stop-del-remote"
            } else {
                "stop-del-embedded"
            },
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        let req = make_create([0xB1; 16], JobTier::OnDemand, now + 60_000);
        let tenant_id = req.tenant_id;
        let job_id = shared_log
            .append_create(None, req, now)
            .expect("create sandbox")
            .job_id;
        let item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch, got {other:?}"),
        };
        assert_eq!(item.job_id, job_id);
        assert_eq!(shared_log.list_workers()[0].active_jobs, 1);

        // API records M2 ownership and Moved exit (without result), then tenant deletes M2.
        shared_log
            .record_manifest_owner(job_id, m2.digest, 1)
            .expect("record M2 owner");
        let term = shared_log.ping().1;
        shared_log
            .append_exit(
                term,
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item.epoch,
                    attempt: item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 50,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .expect("API append_exit Moved");
        assert!(
            shared_log
                .remove_manifest_owner(tenant_id, m2.digest)
                .expect("remove M2 owner")
        );

        // Delayed worker ExitReport(Moved, M2) arrives: must be acknowledged, must NOT resurrect
        // M2, and must release the scheduler's tracked placement state.
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item.epoch,
                    attempt: item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 60,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: m2,
            }),
            60,
        );
        assert_eq!(
            try_read_frame(&mut w, Duration::from_secs(2)),
            Some(WorkerMessage::ExitAck {
                job_id,
                attempt: item.attempt,
                epoch: item.epoch,
            }),
            "remote={remote}: expected ExitAck for delayed Moved report after delete"
        );

        let q = shared_log.query_job(job_id);
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.last_snapshot, None);
        assert_eq!(q.result, None);
        assert!(!shared_log.manifest_owned(tenant_id, &m2.digest));
        assert!(
            !shared_log
                .live_job_roots()
                .iter()
                .any(|r| r.manifest_blob == Some(m2) || r.result_blob == Some(m2))
        );
        assert_eq!(
            shared_log.list_workers()[0].active_jobs,
            0,
            "remote={remote}: placement reservation must be released"
        );

        drop(w);
        drop(sched);
        if let Some(ref mut srv) = log_server {
            srv.shutdown();
        }
    }
}

#[test]
fn sandbox_exit_with_invalid_or_unexpected_result_is_recorded_without_result_and_acked() {
    let idx_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let data_tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data);
    let valid_blob = BlobId::new(idx_tag, [0x9E; 32]);
    let wrong_class_blob = BlobId::new(data_tag, [0x9F; 32]);
    let bad_alg_blob = BlobId::new(BlobTag(9), [0xA0; 32]);
    let reserved_bits_blob = BlobId::new(BlobTag(0x91), [0xA1; 32]);

    for remote in [false, true] {
        let tmp = TempDir::new("rvisor-sched-bad-exit-result");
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
                "bad-res-remote"
            } else {
                "bad-res-embedded"
            },
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        // 1. Sandbox Killed exit carrying a non-zero valid result -> recorded without result and acked.
        // 2. Sandbox Moved exit carrying wrong-class result -> recorded without result and acked.
        // 3. Sandbox Moved exit carrying unknown-algorithm result -> recorded without result and acked.
        // 4. Sandbox Moved exit carrying reserved bits in tag (0x91) -> recorded without result and acked.
        let cases = [
            ([0xB2; 16], ExitReason::Killed, valid_blob, 70u64),
            ([0xB3; 16], ExitReason::Moved, wrong_class_blob, 71u64),
            ([0xB4; 16], ExitReason::Moved, bad_alg_blob, 72u64),
            ([0xB8; 16], ExitReason::Moved, reserved_bits_blob, 73u64),
        ];
        for (req_id, reason, result, corr) in cases {
            let req = make_create(req_id, JobTier::OnDemand, now + 60_000);
            let tenant_id = req.tenant_id;
            let job_id = shared_log
                .append_create(None, req, now)
                .expect("create sandbox")
                .job_id;
            let item = match read_frame(&mut w) {
                WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
                other => panic!("expected SpawnBatch, got {other:?}"),
            };
            send_frame(
                &mut w,
                &WorkerMessage::ExitReport(ExitReport {
                    record: ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id,
                        worker_id: join.worker_id,
                        epoch: item.epoch,
                        attempt: item.attempt,
                        exit_code: if reason == ExitReason::Killed { -9 } else { 0 },
                        reason,
                        exited_at_unix_ms: now + 100,
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    },
                    lease_term: join.lease_term,
                    result,
                }),
                corr,
            );
            assert_eq!(
                try_read_frame(&mut w, Duration::from_secs(2)),
                Some(WorkerMessage::ExitAck {
                    job_id,
                    attempt: item.attempt,
                    epoch: item.epoch,
                }),
                "remote={remote} reason={reason:?}: expected ExitAck"
            );
            let q = shared_log.query_job(job_id);
            assert_eq!(q.state, JobState::Exited);
            assert_eq!(q.exit.map(|e| e.reason), Some(reason));
            assert_eq!(q.last_snapshot, None);
            assert_eq!(q.result, None);
            assert!(!shared_log.manifest_owned(tenant_id, &result.digest));
            assert_eq!(shared_log.list_workers()[0].active_jobs, 0);
        }

        // 4. ImageBuild with a wrong-tag receipt downgrades cleanly to Failed and acks (#1366).
        let build_job = shared_log
            .append_create(None, make_image_build_create([0xB5; 16], now + 60_000), now)
            .expect("create image build")
            .job_id;
        let build_item = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch for build, got {other:?}"),
        };
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: build_job,
                    worker_id: join.worker_id,
                    epoch: build_item.epoch,
                    attempt: build_item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Exited,
                    exited_at_unix_ms: now + 110,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: wrong_class_blob,
            }),
            74,
        );
        assert_eq!(
            try_read_frame(&mut w, Duration::from_secs(2)),
            Some(WorkerMessage::ExitAck {
                job_id: build_job,
                attempt: build_item.attempt,
                epoch: build_item.epoch,
            }),
            "remote={remote}: malformed ImageBuild result must downgrade to Failed and ack"
        );
        let q = shared_log.query_job(build_job);
        assert_eq!(q.state, JobState::Exited);
        assert_eq!(q.result, None);
        let exit = q.exit.expect("downgraded build exit");
        assert_eq!(exit.reason, ExitReason::Failed);
        assert_eq!(exit.exit_code, -1);

        drop(w);
        drop(sched);
        if let Some(ref mut srv) = log_server {
            srv.shutdown();
        }
    }
}

#[test]
fn stale_sandbox_moved_exit_report_with_manifest_acks_without_recording_manifest() {
    let tag = BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);
    let m_stale = BlobId::new(tag, [0xA1; 32]);

    for remote in [false, true] {
        let tmp = TempDir::new("rvisor-sched-stale-moved-manifest");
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
                "stale-moved-remote"
            } else {
                "stale-moved-embedded"
            },
            default_probe(HostArch::Arm64, false),
        );
        wait_for_worker_count(&sched, 1, Duration::from_secs(1));
        let now = now_unix_ms();

        let req = make_create([0xB6; 16], JobTier::OnDemand, now + 60_000);
        let tenant_id = req.tenant_id;
        let job_id = shared_log
            .append_create(None, req, now)
            .expect("create sandbox")
            .job_id;
        let item1 = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch 1, got {other:?}"),
        };

        // Stop incarnation 1, then resume into incarnation 2 so the live placement has a newer epoch.
        let m1 = BlobId::new(tag, [0xA2; 32]);
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item1.epoch,
                    attempt: item1.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 50,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: m1,
            }),
            80,
        );
        assert_eq!(
            read_frame(&mut w),
            WorkerMessage::ExitAck {
                job_id,
                attempt: item1.attempt,
                epoch: item1.epoch,
            }
        );

        let mut resume_req = make_create([0xB7; 16], JobTier::OnDemand, now + 60_000);
        resume_req.flags = CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        );
        resume_req.job_id = job_id;
        resume_req.manifest_digest = m1.digest;
        shared_log
            .append_create(None, resume_req, now + 60)
            .expect("resume sandbox");
        let item2 = match read_frame(&mut w) {
            WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
            other => panic!("expected SpawnBatch 2, got {other:?}"),
        };
        assert!(item2.epoch > item1.epoch);

        // Send a stale Moved exit report for incarnation 1's older epoch carrying m_stale.
        send_frame(
            &mut w,
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item1.epoch,
                    attempt: item1.attempt,
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: now + 70,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: m_stale,
            }),
            81,
        );
        assert_eq!(
            try_read_frame(&mut w, Duration::from_secs(2)),
            Some(WorkerMessage::ExitAck {
                job_id,
                attempt: item1.attempt,
                epoch: item1.epoch,
            }),
            "remote={remote}: stale Moved report must be acknowledged"
        );

        let q = shared_log.query_job(job_id);
        assert_eq!(q.state, JobState::Placed);
        assert_eq!(q.placement.map(|p| p.epoch), Some(item2.epoch));
        assert_eq!(q.last_snapshot, Some(m1.digest));
        assert_eq!(q.last_snapshot_incarnation, 1);
        assert!(!shared_log.manifest_owned(tenant_id, &m_stale.digest));
        assert_eq!(shared_log.list_workers()[0].active_jobs, 1);

        drop(w);
        drop(sched);
        if let Some(ref mut srv) = log_server {
            srv.shutdown();
        }
    }
}
