use std::fs;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::{
    DEFAULT_LOG_TLS_SERVER_NAME, LogClient, LogMtlsConfig, LogMtlsConnector, LogPeerRole,
    LogServer, ShardLog, SharedShardLog,
};
use rvisor_infra_svid::{
    MtlsTcpAcceptor, ParsedCert, PeerPolicy, RotatingSvidStore, SvidPemPaths, SvidRole,
    SvidRoleKind, build_mtls_server_config, now_unix_secs, write_svid_pem_files,
};
use rvisor_protocol::{
    JobId, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, TerminateRequest, TerminateStatus, WorkerMessage,
};
use rvisor_worker::wire::{read_worker_frame, write_worker_frame, write_worker_frame_with_version};

use crate::harness::{
    ChildGuard, REGION, TRUST_DOMAIN, bootstrap_authority, build_client_connector, issue_leaf,
    leaf_serial, new_temp_dir, send_signal, wait_for_addr_file, worker_bin,
};

#[test]
fn live_log_scheduler_worker_mtls_and_sighup_rotation() {
    let tmp = new_temp_dir("rvisor-worker-cli-mtls");
    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle_store = auth.trust_bundle_store();
    let bundle = bundle_store.current();

    // 1. Start real mTLS LogServer (`rvisor-infra-log`).
    let log_leaf = issue_leaf(&auth, &SvidRole::log(REGION, "shard-0", "log-1"), now);
    let log_resolver = Arc::new(RotatingSvidStore::new(&log_leaf).expect("log resolver"));
    let log_mtls_cfg = LogMtlsConfig::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        log_resolver,
        bundle_store.clone(),
    )
    .with_expected_shard("shard-0")
    .with_allowed_roles(LogPeerRole::control_plane());
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut log_server =
        LogServer::bind_with_mtls("127.0.0.1:0", shared_log, log_mtls_cfg).expect("bind mTLS log");
    let log_addr = log_server.local_addr();

    // 2. Start mTLS Scheduler that:
    //    - verifies `log <-> scheduler` over mTLS (`LogClient::connect_with_mtls`),
    //    - accepts `Worker` SVIDs over mTLS (`MtlsTcpAcceptor`),
    //    - records every peer leaf serial seen on `JoinRequest`,
    //    - serves `JoinResponse` + `LeaseRenewResponse` continuously,
    //    - supports closing the active session on demand so we can test worker reconnect!
    let sched_leaf = issue_leaf(&auth, &SvidRole::scheduler(REGION, "sched-1"), now);
    let sched_resolver = Arc::new(RotatingSvidStore::new(&sched_leaf).expect("sched resolver"));
    let sched_log_connector = LogMtlsConnector::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Some("shard-0".into()),
        Arc::clone(&sched_resolver),
        bundle_store.clone(),
    )
    .expect("sched log connector");
    let mut sched_log_client = LogClient::connect_with_mtls(
        log_addr,
        Duration::from_secs(3),
        &sched_log_connector,
        DEFAULT_LOG_TLS_SERVER_NAME,
    )
    .expect("scheduler connects to mTLS LogServer");
    let (shard_id, leader_term, _) = sched_log_client.ping().expect("scheduler->log mTLS ping");
    assert_eq!((shard_id, leader_term), (0, LeaderTerm(1)));

    let sched_policy = PeerPolicy::roles_in_region(
        TRUST_DOMAIN.to_owned(),
        REGION.to_owned(),
        [SvidRoleKind::Worker],
    );
    let sched_server_cfg = build_mtls_server_config(
        Arc::clone(&sched_resolver),
        bundle_store.clone(),
        sched_policy,
    )
    .expect("sched server TLS config");
    let sched_acceptor =
        MtlsTcpAcceptor::new(sched_server_cfg).with_handshake_timeout(Duration::from_secs(3));
    let sched_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock mTLS scheduler");
    sched_listener
        .set_nonblocking(true)
        .expect("set_nonblocking sched_listener");
    let sched_addr = sched_listener.local_addr().expect("sched local_addr");

    let stop_sched = Arc::new(AtomicBool::new(false));
    let drop_session = Arc::new(AtomicBool::new(false));
    let join_count = Arc::new(AtomicU64::new(0));
    let joined_serials: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let lease_renewals = Arc::new(AtomicU64::new(0));

    let sched_thread = {
        let stop = Arc::clone(&stop_sched);
        let drop_sess = Arc::clone(&drop_session);
        let joins = Arc::clone(&join_count);
        let serials = Arc::clone(&joined_serials);
        let renewals = Arc::clone(&lease_renewals);
        thread::spawn(move || {
            let mut lease_seq: u64 = 1;
            while !stop.load(Ordering::Acquire) {
                let tcp = match sched_listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = tcp.set_nonblocking(false);
                let _ = tcp.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = tcp.set_write_timeout(Some(Duration::from_secs(3)));
                let Ok(mut mtls_stream) = sched_acceptor.accept(tcp) else {
                    continue;
                };

                let Ok(Some((hdr, WorkerMessage::JoinRequest(_)))) =
                    read_worker_frame(&mut mtls_stream)
                else {
                    continue;
                };
                joins.fetch_add(1, Ordering::AcqRel);

                let resp = WorkerMessage::JoinResponse(JoinResponse {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                    worker_id: 7,
                    lease_term: LeaseTerm(lease_seq),
                    lease_duration_ms: 1_200,
                    fence_margin_ms: 200,
                    telemetry_interval_ms: 500,
                    tunnel_key: [0u8; 32],
                });
                lease_seq += 1;
                if write_worker_frame_with_version(
                    &mut mtls_stream,
                    PROTOCOL_VERSION,
                    &resp,
                    hdr.correlation_id,
                )
                .and_then(|()| mtls_stream.flush())
                .is_err()
                {
                    continue;
                }

                // Serve LeaseRenewRequests until `stop` or `drop_sess` fires.
                while !stop.load(Ordering::Acquire) {
                    if drop_sess.swap(false, Ordering::AcqRel) {
                        break;
                    }
                    match read_worker_frame(&mut mtls_stream) {
                        Ok(Some((fhdr, WorkerMessage::LeaseRenewRequest(req)))) => {
                            renewals.fetch_add(1, Ordering::AcqRel);
                            let reply = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                                worker_id: req.worker_id,
                                lease_term: req.current_lease_term,
                                lease_duration_ms: 1_200,
                                fence_margin_ms: 200,
                                accepted: true,
                            });
                            if write_worker_frame_with_version(
                                &mut mtls_stream,
                                PROTOCOL_VERSION,
                                &reply,
                                fhdr.correlation_id,
                            )
                            .and_then(|()| mtls_stream.flush())
                            .is_err()
                            {
                                break;
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                }

                // Record the verified peer leaf serial presented on this mTLS session.
                let (conn, _sock) = mtls_stream.into_inner();
                let peer_serial = ParsedCert::from_der(
                    conn.peer_certificates()
                        .expect("worker presented leaf cert")[0]
                        .as_ref(),
                )
                .expect("parse worker peer cert")
                .serial;
                serials.lock().unwrap().push(peer_serial);
            }
        })
    };

    // 3. Write initial Worker SVID (serial 1) PEMs to disk and spawn `rvisor-worker`.
    let worker_paths = SvidPemPaths::new(
        tmp.path().join("worker.crt"),
        tmp.path().join("worker.key"),
        tmp.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    let worker_leaf1 = issue_leaf(&auth, &SvidRole::worker(REGION, "worker-1"), now);
    let serial1 = leaf_serial(&worker_leaf1);
    write_svid_pem_files(&worker_paths, &worker_leaf1, &bundle).expect("write worker leaf 1");

    let addr_file = tmp.path().join("worker.addr");
    let blob_dir = tmp.path().join("blobs");
    let journal_dir = tmp.path().join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let mut worker = ChildGuard(
        Command::new(worker_bin())
            .args([
                "--control-plane",
                &sched_addr.to_string(),
                "--listen",
                "127.0.0.1:0",
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--journal-dir",
                journal_dir.to_str().unwrap(),
                "--tls-cert",
                worker_paths.cert_chain.to_str().unwrap(),
                "--tls-key",
                worker_paths.private_key.to_str().unwrap(),
                "--tls-trust-bundle",
                worker_paths.trust_bundle.to_str().unwrap(),
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-region",
                REGION,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn rvisor-worker"),
    );

    let worker_listen_addr = wait_for_addr_file(&addr_file, Duration::from_secs(5));

    // Wait for worker to complete initial mTLS join.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if join_count.load(Ordering::Acquire) >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        join_count.load(Ordering::Acquire),
        1,
        "worker must join mTLS scheduler"
    );

    // 4. Verify worker `--listen` rejects plaintext clients cleanly.
    {
        let mut plain = TcpStream::connect(worker_listen_addr).expect("tcp connect");
        plain
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let req = WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(0, 999),
            epoch: PlacementEpoch(1),
            grace_ms: 100,
        });
        let _ = write_worker_frame(&mut plain, &req, 10);
        let res = read_worker_frame(&mut plain);
        assert!(
            matches!(res, Ok(None) | Err(_)),
            "plaintext client must be rejected by mTLS worker --listen, got {res:?}"
        );
    }

    // 5. Verify worker `--listen` rejects unauthorized SPIFFE role (`Worker`).
    {
        let peer_worker_leaf = issue_leaf(&auth, &SvidRole::worker(REGION, "worker-2"), now);
        let peer_worker_conn =
            build_client_connector(&peer_worker_leaf, &bundle_store, SvidRoleKind::Worker);
        if let Ok(mut s) = peer_worker_conn.connect(worker_listen_addr, TRUST_DOMAIN) {
            let _ = s.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
            let req = WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id: JobId::new(0, 999),
                epoch: PlacementEpoch(1),
                grace_ms: 100,
            });
            let _ = write_worker_frame(&mut s, &req, 11);
            let _ = s.flush();
            let res = read_worker_frame(&mut s);
            assert!(
                matches!(res, Ok(None) | Err(_)),
                "unauthorized Worker role must be rejected on --listen, got {res:?}"
            );
        }
    }

    // 6. Verify authorized `Api` SVID connects to worker `--listen`, observes serial 1,
    //    and gets a valid `TerminateResponse`.
    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    let api_connector = build_client_connector(&api_leaf, &bundle_store, SvidRoleKind::Worker);
    {
        let mut s = api_connector
            .connect(worker_listen_addr, TRUST_DOMAIN)
            .expect("API connects to worker --listen over mTLS");
        let _ = s.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        let req = WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(0, 4242),
            epoch: PlacementEpoch(1),
            grace_ms: 100,
        });
        write_worker_frame(&mut s, &req, 12).expect("write TerminateRequest");
        s.flush().expect("flush TerminateRequest");
        let (hdr, reply) = read_worker_frame(&mut s)
            .expect("read TerminateResponse")
            .expect("frame present");
        assert_eq!(hdr.correlation_id, 12);
        assert!(
            matches!(
                reply,
                WorkerMessage::TerminateResponse(r)
                    if r.job_id == JobId::new(0, 4242) && r.status == TerminateStatus::NotFound
            ),
            "unexpected TerminateResponse: {reply:?}"
        );
        let (conn, _tcp) = s.into_inner();
        let observed = ParsedCert::from_der(conn.peer_certificates().unwrap()[0].as_ref())
            .expect("parse worker leaf")
            .serial;
        assert_eq!(observed, serial1, "expected initial leaf serial 1");
    }

    // 6b. Verify per-RPC SPIFFE role enforcement on `--listen`:
    //     - `Api` SVID is authorized for `ExecRequest` (reaches `exec::run` timestamp check -> errno -74).
    //     - `Edge` SVID is permitted `ConsoleReadRequest`, but denied `ExecRequest` before
    //       `exec::run` timestamp check (anti-oracle errno -3, never -74).
    let stale_exec_req = WorkerMessage::ExecRequest(rvisor_protocol::WorkerExecRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 4242),
        epoch: PlacementEpoch(1),
        request_id: [0x55; 16],
        issued_unix_ms: 0,
        exec: rvisor_protocol::RuntimeExec {
            argv: vec!["/bin/true".into()],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 1_000,
        },
        auth: [0u8; 32],
    });
    {
        let mut s = api_connector
            .connect(worker_listen_addr, TRUST_DOMAIN)
            .expect("API connects to worker --listen for ExecRequest authz check");
        let _ = s.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        write_worker_frame(&mut s, &stale_exec_req, 13).expect("write API ExecRequest");
        s.flush().expect("flush API ExecRequest");
        let (hdr, reply) = read_worker_frame(&mut s)
            .expect("read API ExecResponse")
            .expect("frame present");
        assert_eq!(hdr.correlation_id, 13);
        assert!(
            matches!(
                reply,
                WorkerMessage::ExecResponse(ref r)
                    if r.job_id == JobId::new(0, 4242)
                        && matches!(
                            r.result,
                            rvisor_protocol::RuntimeExecResult::Failed { code: -74, .. }
                        )
            ),
            "Api SVID must pass authorization and reach exec window check (-74), got {reply:?}"
        );
    }
    let edge_leaf = issue_leaf(&auth, &SvidRole::edge(REGION, "edge-1"), now);
    let edge_connector = build_client_connector(&edge_leaf, &bundle_store, SvidRoleKind::Worker);
    {
        let mut s = edge_connector
            .connect(worker_listen_addr, TRUST_DOMAIN)
            .expect("Edge connects to worker --listen over mTLS");
        let _ = s.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        let read_req = WorkerMessage::ConsoleReadRequest(rvisor_protocol::ConsoleReadRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(0, 4242),
            epoch: PlacementEpoch(1),
            offset: 0,
            max_len: 64,
            auth: [0u8; 32],
        });
        write_worker_frame(&mut s, &read_req, 14).expect("write ConsoleReadRequest");
        s.flush().expect("flush ConsoleReadRequest");
        let (hdr, reply) = read_worker_frame(&mut s)
            .expect("read ConsoleReadResponse")
            .expect("frame present");
        assert_eq!(hdr.correlation_id, 14);
        assert!(
            matches!(
                reply,
                WorkerMessage::ConsoleReadResponse(ref r)
                    if r.job_id == JobId::new(0, 4242)
                        && r.status == rvisor_protocol::ConsoleStatus::NotFound
            ),
            "Edge must be permitted ConsoleReadRequest, got {reply:?}"
        );
    }
    {
        let mut s = edge_connector
            .connect(worker_listen_addr, TRUST_DOMAIN)
            .expect("Edge connects to worker --listen for denied ExecRequest");
        let _ = s.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        write_worker_frame(&mut s, &stale_exec_req, 15).expect("write Edge ExecRequest");
        s.flush().expect("flush Edge ExecRequest");
        let (hdr, reply) = read_worker_frame(&mut s)
            .expect("read Edge ExecResponse")
            .expect("frame present");
        assert_eq!(hdr.correlation_id, 15);
        assert!(
            matches!(
                reply,
                WorkerMessage::ExecResponse(ref r)
                    if r.job_id == JobId::new(0, 4242)
                        && matches!(
                            r.result,
                            rvisor_protocol::RuntimeExecResult::Failed { code: -3, .. }
                        )
            ),
            "Edge SVID must be denied ExecRequest before exec window check (-3), got {reply:?}"
        );
    }

    // 7. Overwrite worker leaf PEMs on disk with serial 2 and send `SIGHUP`.
    let worker_leaf2 = issue_leaf(&auth, &SvidRole::worker(REGION, "worker-1"), now + 1);
    let serial2 = leaf_serial(&worker_leaf2);
    assert_ne!(serial1, serial2, "rotated leaf must have distinct serial");
    write_svid_pem_files(&worker_paths, &worker_leaf2, &bundle).expect("write worker leaf 2");

    let renewals_before = lease_renewals.load(Ordering::Acquire);
    send_signal(worker.id(), "HUP");

    // Poll until new `Api` connection to `--listen` observes serial 2.
    let mut saw_serial2 = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(s) = api_connector.connect(worker_listen_addr, TRUST_DOMAIN) {
            let (conn, _tcp) = s.into_inner();
            let observed = ParsedCert::from_der(conn.peer_certificates().unwrap()[0].as_ref())
                .expect("parse worker leaf")
                .serial;
            if observed == serial2 {
                saw_serial2 = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        saw_serial2,
        "new Api mTLS connection to worker --listen must observe rotated leaf serial 2 after SIGHUP"
    );

    // 8. Verify existing scheduler control-plane session stays alive and continues
    //    renewing its lease after SIGHUP!
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if lease_renewals.load(Ordering::Acquire) > renewals_before {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        lease_renewals.load(Ordering::Acquire) > renewals_before,
        "existing scheduler session must remain alive and continue renewing leases after SIGHUP"
    );
    assert_eq!(
        join_count.load(Ordering::Acquire),
        1,
        "SIGHUP must not drop the existing scheduler session"
    );

    // 9. Close the scheduler session and verify the worker reconnects presenting serial 2!
    drop_session.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if join_count.load(Ordering::Acquire) >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        join_count.load(Ordering::Acquire) >= 2,
        "worker must reconnect to scheduler after session close"
    );

    // 10. Verify `log <-> scheduler` mTLS link is still healthy, then send `SIGTERM`
    //     to `rvisor-worker` and verify clean exit code 0 and recorded peer serials [serial1, serial2].
    assert_eq!(
        sched_log_client.ping().expect("post-rotation log ping").0,
        0
    );

    send_signal(worker.id(), "TERM");
    let status = worker
        .wait_timeout(Duration::from_secs(5))
        .expect("worker must exit cleanly on SIGTERM");
    assert!(
        status.success(),
        "expected clean exit 0 on SIGTERM, got {status:?}"
    );

    stop_sched.store(true, Ordering::Release);
    let _ = sched_thread.join();
    log_server.shutdown();

    let recorded_serials = joined_serials.lock().unwrap().clone();
    assert!(
        recorded_serials.len() >= 2,
        "expected at least 2 recorded scheduler mTLS sessions, got {}",
        recorded_serials.len()
    );
    assert_eq!(
        recorded_serials[0], serial1,
        "initial scheduler join must present serial 1"
    );
    assert_eq!(
        recorded_serials[1], serial2,
        "reconnected scheduler join must present rotated serial 2"
    );
}
