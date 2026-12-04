use std::fs;
use std::net::TcpListener;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, JobId, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, SpawnBatch, SpawnItem, TerminateRequest,
    WorkerMessage,
};

use crate::harness::{
    TempDir, accept_with_timeout, assert_fenced_spawn_refused_or_closed, make_item, read_frame_raw,
    spawn_worker_with_args, wait_for_pid_exit, write_m5_warden_launcher, write_msg_ver,
};

#[test]
fn self_fence_kills_live_wardens_on_renewal_refusal_and_partition_expiry() {
    let tmp = TempDir::new("rvisor-m5-self-fence");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // --- Part A: Explicit LeaseRenewResponse { accepted: false } ---
    {
        let blob_dir = tmp.0.join("blobs-refused");
        let journal_dir = tmp.0.join("journal-refused");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 401,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 600,
                fence_margin_ms: 200,
                tunnel_key: [0x44; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x41, 1, 1, 100, 32)],
            }),
            200,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::SpawnReadyEvent(ev) = m {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                break;
            }
        }
        let warden_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        // Wait for LeaseRenewRequest and explicitly REFUSE it.
        loop {
            let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::LeaseRenewRequest(_) = m {
                write_msg_ver(
                    &mut conn,
                    PROTOCOL_VERSION,
                    &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: 401,
                        lease_term: LeaseTerm(1),
                        lease_duration_ms: 0,
                        fence_margin_ms: 0,
                        accepted: false,
                    }),
                    rhdr.correlation_id,
                );
                break;
            }
        }

        // Unresponsive warden must be hard-killed immediately upon self-fence!
        assert!(
            wait_for_pid_exit(warden_pid, Duration::from_secs(2)),
            "self-fencing on refused lease renewal must kill live warden pid {warden_pid}"
        );

        // Subsequent SpawnBatch on the fenced session must be refused with StaleLeaseTerm
        // or rejected because the fenced session already closed to rejoin (#2228).
        assert_fenced_spawn_refused_or_closed(
            &mut conn,
            SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x42, 1, 2, 100, 32)],
            },
            201,
        );

        drop(conn);
        worker.kill_and_reap();
    }

    // --- Part B: Control plane partitioned (no LeaseRenewResponse) past monotonic fence ---
    {
        let blob_dir = tmp.0.join("blobs-partition");
        let journal_dir = tmp.0.join("journal-partition");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        let grant_start = Instant::now();
        // 800ms lease, 300ms fence margin -> worker must self-fence at ~500ms, strictly < 800ms!
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 402,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 800,
                fence_margin_ms: 300,
                tunnel_key: [0x45; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x43, 1, 1, 100, 32)],
            }),
            210,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::SpawnReadyEvent(ev) = m {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                break;
            }
        }
        let warden_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        // Read LeaseRenewRequest but DO NOT reply (simulate network partition!).
        loop {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if matches!(m, WorkerMessage::LeaseRenewRequest(_)) {
                break;
            }
        }

        assert!(
            wait_for_pid_exit(warden_pid, Duration::from_secs(2)),
            "partitioned worker must self-fence and kill live warden pid {warden_pid}"
        );
        let kill_elapsed = grant_start.elapsed();
        assert!(
            kill_elapsed < Duration::from_millis(790),
            "warden must be killed before full 800ms lease lapse (killed at {kill_elapsed:?})"
        );

        // New spawns must be refused with StaleLeaseTerm (or the fenced session closed to rejoin).
        assert_fenced_spawn_refused_or_closed(
            &mut conn,
            SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x44, 1, 2, 100, 32)],
            },
            211,
        );

        drop(conn);
        worker.kill_and_reap();

        // A fresh worker join establishing a higher LeaseTerm(2) resumes accepting spawns cleanly.
        let cp_fresh = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp_fresh_addr = cp_fresh.local_addr().unwrap();
        let mut worker_fresh =
            spawn_worker_with_args(cp_fresh_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn_fresh = accept_with_timeout(&cp_fresh, Duration::from_secs(3));
        let (hdr_fresh, _) = read_frame_raw(&mut conn_fresh).unwrap();
        write_msg_ver(
            &mut conn_fresh,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 402,
                lease_term: LeaseTerm(2),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x46; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr_fresh.correlation_id,
        );
        write_msg_ver(
            &mut conn_fresh,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                items: vec![make_item(0x45, 1, 3, 100, 32)],
            }),
            212,
        );
        let mut admitted_fresh = false;
        let mut ready_fresh = false;
        while !admitted_fresh || !ready_fresh {
            let (_, m) = read_frame_raw(&mut conn_fresh).unwrap();
            match m {
                WorkerMessage::SpawnAdmitReply(r) if r.job_id == JobId::new(1, 3) => {
                    assert_eq!(r.decision, AdmitDecision::Admitted);
                    admitted_fresh = true;
                }
                WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == JobId::new(1, 3) => {
                    assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                    ready_fresh = true;
                }
                _ => {}
            }
        }
        // Cleanly terminate and force-reap the fresh warden before exiting the test.
        write_msg_ver(
            &mut conn_fresh,
            PROTOCOL_VERSION,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                job_id: JobId::new(1, 3),
                epoch: PlacementEpoch(1),
                grace_ms: 50,
            }),
            213,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn_fresh).unwrap();
            if let WorkerMessage::ExitReport(rep) = m
                && rep.record.job_id == JobId::new(1, 3)
            {
                break;
            }
        }
        drop(conn_fresh);
        worker_fresh.kill_and_reap();
    }
}

#[test]
fn self_fence_aborts_in_flight_spawn_and_kills_multiple_wardens_in_parallel() {
    let tmp = TempDir::new("rvisor-m5-fence-parallel");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // --- Part A: In-flight slow spawn cannot emit `Ready` once worker self-fences ---
    {
        let blob_dir = tmp.0.join("blobs-inflight");
        let journal_dir = tmp.0.join("journal-inflight");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "slow_ready");

        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        // Renewal fires at ~150ms while `slow_ready` warden sleeps 350ms before Ready!
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 811,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 450,
                fence_margin_ms: 150,
                tunnel_key: [0x82; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x83, 1, 1, 100, 32)],
            }),
            710,
        );
        let mut admitted = false;
        let mut refused_renew = false;
        let mut failed_outcome = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !failed_outcome {
            let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
            match m {
                WorkerMessage::SpawnAdmitReply(r) => {
                    assert_eq!(r.decision, AdmitDecision::Admitted);
                    admitted = true;
                }
                WorkerMessage::LeaseRenewRequest(_) if !refused_renew => {
                    refused_renew = true;
                    write_msg_ver(
                        &mut conn,
                        PROTOCOL_VERSION,
                        &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                            worker_id: 811,
                            lease_term: LeaseTerm(1),
                            lease_duration_ms: 0,
                            fence_margin_ms: 0,
                            accepted: false,
                        }),
                        rhdr.correlation_id,
                    );
                }
                WorkerMessage::SpawnReadyEvent(ev) => match ev.outcome {
                    ReadyOutcome::Ready { .. } => {
                        panic!("in-flight spawn must NEVER emit Ready after self-fence");
                    }
                    ReadyOutcome::Failed { .. } => {
                        failed_outcome = true;
                    }
                },
                _ => {}
            }
        }
        assert!(admitted && refused_renew && failed_outcome);
        if let Ok(pid_str) = fs::read_to_string(blob_dir.join("job-1-1.pid"))
            && let Ok(pid) = pid_str.trim().parse::<u32>()
        {
            assert!(
                wait_for_pid_exit(pid, Duration::from_secs(2)),
                "aborted in-flight warden pid {pid} must be killed and reaped"
            );
        }

        drop(conn);
        worker.kill_and_reap();
    }

    // --- Part B: Multiple unresponsive sandboxes are killed in parallel promptly ---
    {
        let blob_dir = tmp.0.join("blobs-multi");
        let journal_dir = tmp.0.join("journal-multi");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 812,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 800,
                fence_margin_ms: 200,
                tunnel_key: [0x83; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        let items: Vec<SpawnItem> = (1..=4u64)
            .map(|seq| make_item(0x84 + seq as u8, 1, seq, 100, 32))
            .collect();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items,
            }),
            720,
        );

        let mut ready_count = 0usize;
        let mut renew_corr = None;
        while ready_count < 4 {
            let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
            match m {
                WorkerMessage::SpawnReadyEvent(ev) => {
                    assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                    ready_count += 1;
                }
                WorkerMessage::LeaseRenewRequest(_) => {
                    renew_corr = Some(rhdr.correlation_id);
                }
                _ => {}
            }
        }
        let pids: Vec<u32> = (1..=4u64)
            .map(|seq| {
                fs::read_to_string(blob_dir.join(format!("job-1-{seq}.pid")))
                    .unwrap()
                    .trim()
                    .parse::<u32>()
                    .unwrap()
            })
            .collect();

        let corr = match renew_corr {
            Some(c) => c,
            None => loop {
                let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
                if matches!(m, WorkerMessage::LeaseRenewRequest(_)) {
                    break rhdr.correlation_id;
                }
            },
        };
        let fence_start = Instant::now();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 812,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 0,
                fence_margin_ms: 0,
                accepted: false,
            }),
            corr,
        );

        for pid in pids {
            assert!(
                wait_for_pid_exit(pid, Duration::from_secs(2)),
                "sandbox pid {pid} must be killed promptly on parallel self-fence"
            );
        }
        assert!(
            fence_start.elapsed() < Duration::from_millis(600),
            "parallel self-fence across 4 unresponsive sandboxes took too long: {:?}",
            fence_start.elapsed()
        );

        drop(conn);
        worker.kill_and_reap();
    }
}
