use std::io;
use std::net::TcpListener;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch};
use rvisor_ring::RingError;
use rvisor_worker::live_upgrade::{
    HandoverAck, HandoverEnvelope, StandbyHandoverSession, UpgradeError, WorkerUpgradeCoordinator,
    WorkerUpgradeState, recv_handover_ack, send_handover_ack, send_handover_request,
};
use rvisor_worker::net::{NetConfig, StandbyWorkerNet, WorkerNet};
use rvisor_worker_switch::{
    EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory, ManualClock,
    MockUpstreamResolver, NicFrame, RateLimits, SandboxRegistration, SharedMemNicPort, Switch,
    SwitchConfig, SwitchUpgradeError, UdpTunnelTransport, build_ipv6_udp_packet, derive_subkey,
};

use crate::harness::{
    TempDirGuard, attach_live_sandbox, deterministic_bytes, establish_tcp, sample_envelope,
    send_test_tunnel_datagram, test_net_config, transfer_stream, wait_until,
};

#[test]
fn atomic_rollback_on_rejected_handover_leaves_tcp_uninterrupted() {
    let tmp = TempDirGuard::new("rollback");
    let cfg = test_net_config();
    let worker_id = 78;
    let region_id = 3;
    let tunnel_key = [0x66; 32];

    let active_net =
        WorkerNet::start(&cfg, worker_id, region_id, tunnel_key).expect("start active WorkerNet");
    let tunnel_addr = active_net.tunnel_addr();
    assert_ne!(tunnel_addr.port(), 0);

    let lease = Instant::now() + Duration::from_secs(60);
    let job_a = JobId::new(2, 201);
    let job_b = JobId::new(2, 202);

    let sb_a = attach_live_sandbox(
        &active_net,
        tmp.path(),
        job_a,
        PlacementEpoch(1),
        lease,
        None,
    );
    let sb_b = attach_live_sandbox(
        &active_net,
        tmp.path(),
        job_b,
        PlacementEpoch(1),
        lease,
        None,
    );

    let (client_sock, server_sock) = establish_tcp(&sb_a, &sb_b, 9090);
    let pre = deterministic_bytes(3, 16 * 1024);
    assert_eq!(
        transfer_stream(&sb_a, client_sock, &sb_b, server_sock, &pre),
        pre
    );

    let (active_handover_sock, standby_handover_sock) = UnixStream::pair().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (job_a_ctl, _job_a_peer) = UnixStream::pair().unwrap();
    let (job_b_ctl, _job_b_peer) = UnixStream::pair().unwrap();
    let envelope = sample_envelope(worker_id, job_a, job_b);

    let standby_cfg = cfg.clone();
    let standby_thread = thread::spawn(move || {
        let session = StandbyHandoverSession::prepare(
            &standby_handover_sock,
            Some((&standby_cfg, worker_id, region_id, tunnel_key)),
        )
        .expect("standby prepare");

        let standby_net = session.standby_net().expect("standby switch prepared");
        assert_eq!(standby_net.sandbox_count(), 2);
        assert_eq!(standby_net.shm_port_count(), 2);

        // Inject a standby validation failure: abort standby switch (zero SHM writes) and reject.
        session
            .reject_and_abort(&standby_handover_sock, "injected fault")
            .expect("send rejected ack");
    });

    let mut coordinator = WorkerUpgradeCoordinator::new();
    coordinator.begin_upgrade().unwrap();
    let listen_fds = [listener.as_fd()];
    let job_fds = [job_a_ctl.as_fd(), job_b_ctl.as_fd()];

    let err = coordinator
        .execute_handover_with_net(
            &active_handover_sock,
            &envelope,
            &listen_fds,
            &job_fds,
            Some(&active_net),
            Duration::from_secs(10),
        )
        .expect_err("handover must fail on standby rejection");

    match err {
        UpgradeError::Rejected { reason } => assert_eq!(reason, "injected fault"),
        other => panic!("expected UpgradeError::Rejected, got {other:?}"),
    }
    standby_thread.join().expect("join standby thread");

    // Coordinator rolled back to Active and active_net NEVER stopped.
    assert_eq!(coordinator.state(), WorkerUpgradeState::Active);
    assert_eq!(active_net.attached_sandbox_count(), 2);
    assert_eq!(active_net.switch().registered_sandbox_count(), 2);
    assert_eq!(
        active_net.tunnel_addr(),
        tunnel_addr,
        "tunnel address must be unchanged after aborted upgrade"
    );
    assert_eq!(active_net.switch().stats().tunnel_rx_datagrams, 0);
    send_test_tunnel_datagram(tunnel_addr, region_id, tunnel_key);
    assert!(
        wait_until(Duration::from_secs(5), || {
            active_net.switch().stats().tunnel_rx_datagrams == 1
        }),
        "active switch did not receive tunnel datagram at {tunnel_addr} after abort: {:?}",
        active_net.switch().stats()
    );
    assert_eq!(active_net.switch().stats().crypto_auth_drops, 0);

    // The exact same established TCP connection continues streaming uninterrupted.
    for round in 0u8..3 {
        let ab = deterministic_bytes(30 + round, 24 * 1024);
        assert_eq!(
            transfer_stream(&sb_a, client_sock, &sb_b, server_sock, &ab),
            ab
        );
        let ba = deterministic_bytes(40 + round, 24 * 1024);
        assert_eq!(
            transfer_stream(&sb_b, server_sock, &sb_a, client_sock, &ba),
            ba
        );
    }

    drop(sb_a);
    drop(sb_b);
    active_net.stop();
}

#[test]
fn fail_closed_on_mismatched_tunnel_key_rolls_back_cleanly() {
    let tmp = TempDirGuard::new("authfail");
    let cfg = test_net_config();
    let worker_id = 79;
    let region_id = 3;
    let active_key = [0x55; 32];
    let wrong_standby_key = [0xEE; 32];

    let active_net =
        WorkerNet::start(&cfg, worker_id, region_id, active_key).expect("start active WorkerNet");

    let lease = Instant::now() + Duration::from_secs(60);
    let job_a = JobId::new(3, 301);
    let job_b = JobId::new(3, 302);

    let sb_a = attach_live_sandbox(
        &active_net,
        tmp.path(),
        job_a,
        PlacementEpoch(1),
        lease,
        None,
    );
    let sb_b = attach_live_sandbox(
        &active_net,
        tmp.path(),
        job_b,
        PlacementEpoch(1),
        lease,
        None,
    );

    let (client_sock, server_sock) = establish_tcp(&sb_a, &sb_b, 9091);
    let pre = deterministic_bytes(5, 16 * 1024);
    assert_eq!(
        transfer_stream(&sb_a, client_sock, &sb_b, server_sock, &pre),
        pre
    );

    let (active_handover_sock, standby_handover_sock) = UnixStream::pair().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (job_a_ctl, _job_a_peer) = UnixStream::pair().unwrap();
    let (job_b_ctl, _job_b_peer) = UnixStream::pair().unwrap();
    let envelope = sample_envelope(worker_id, job_a, job_b);

    let standby_cfg = cfg.clone();
    let standby_thread = thread::spawn(move || {
        let err = match StandbyHandoverSession::prepare(
            &standby_handover_sock,
            Some((&standby_cfg, worker_id, region_id, wrong_standby_key)),
        ) {
            Ok(_) => panic!("mismatched tunnel_key must fail Phase 1 prepare"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                UpgradeError::SwitchUpgrade(SwitchUpgradeError::AuthFailed)
            ),
            "expected SwitchUpgradeError::AuthFailed, got {err:?}"
        );
        send_handover_ack(
            &standby_handover_sock,
            &HandoverAck::Rejected {
                reason: format!("switch prepare failed: {err}"),
            },
        )
        .expect("send rejected ack after auth failure");
    });

    let mut coordinator = WorkerUpgradeCoordinator::new();
    coordinator.begin_upgrade().unwrap();
    let listen_fds = [listener.as_fd()];
    let job_fds = [job_a_ctl.as_fd(), job_b_ctl.as_fd()];

    let err = coordinator
        .execute_handover_with_net(
            &active_handover_sock,
            &envelope,
            &listen_fds,
            &job_fds,
            Some(&active_net),
            Duration::from_secs(10),
        )
        .expect_err("active handover must fail when standby fails HMAC auth");

    assert!(
        matches!(
            err,
            UpgradeError::Rejected { .. } | UpgradeError::SwitchUpgrade(_)
        ),
        "expected Rejected or SwitchUpgrade error, got {err:?}"
    );
    standby_thread.join().expect("join standby thread");

    // Active rolled back cleanly to Active and its switch never stopped.
    assert_eq!(coordinator.state(), WorkerUpgradeState::Active);
    assert_eq!(active_net.attached_sandbox_count(), 2);
    assert_eq!(active_net.switch().registered_sandbox_count(), 2);

    // Existing TCP connection continues streaming uninterrupted.
    let post_ab = deterministic_bytes(51, 24 * 1024);
    assert_eq!(
        transfer_stream(&sb_a, client_sock, &sb_b, server_sock, &post_ab),
        post_ab
    );
    let post_ba = deterministic_bytes(52, 24 * 1024);
    assert_eq!(
        transfer_stream(&sb_b, server_sock, &sb_a, client_sock, &post_ba),
        post_ba
    );

    drop(sb_a);
    drop(sb_b);
    active_net.stop();
}

#[test]
fn standby_refuses_legacy_tenant_network_and_active_keeps_forwarding() {
    let tenant_id = 9;
    let job_id = JobId::new(0, 8);
    // A future job (0, 9) in another tenant would share the legacy home network.
    assert_eq!(JobId::new(0, 9).private_network_id(), Some(tenant_id));

    let cfg = NetConfig::default();
    let worker_id = 79;
    let region_id = 3;
    let tunnel_key = [0x55; 32];
    for network_id in [tenant_id, job_id.private_network_id().unwrap()] {
        let active = Switch::new(
            SwitchConfig::new(
                worker_id,
                region_id,
                tunnel_key,
                derive_subkey(&tunnel_key, b"rvisor-worker switch policy tokens"),
            ),
            Arc::new(UdpTunnelTransport::bind(cfg.tunnel_bind).unwrap()),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            Arc::new(ManualClock::new(0)),
            None,
        )
        .unwrap();
        let (port, mut warden) = SharedMemNicPort::pair().unwrap();
        let ip = active
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id,
                network_id,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: 60_000,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .unwrap();
        let (tx, rx) = UnixStream::pair().unwrap();
        active.send_upgrade_prepare(&tx).unwrap();
        let prepared =
            StandbyWorkerNet::prepare_from_peer(&cfg, worker_id, region_id, tunnel_key, &rx);

        if network_id == tenant_id {
            let err = prepared
                .err()
                .expect("standby accepted the legacy tenant network");
            assert!(
                matches!(
                    err,
                    SwitchUpgradeError::HomeNetworkMismatch { job_id: id, network_id: n }
                        if id == job_id && n == tenant_id
                ),
                "{err:?}"
            );
            assert!(err.to_string().contains("home network 9"), "{err}");
            assert_eq!(active.registered_sandbox_count(), 1);
            let frame =
                NicFrame::new_ip(build_ipv6_udp_packet(ip, ip, 4000, 5000, b"after refusal"));
            warden.tx_send(&frame).unwrap();
            active.poll_once();
            assert_eq!(warden.try_recv().unwrap().payload, frame.payload);
        } else {
            assert_eq!(
                prepared
                    .expect("standby accepts the job's private network")
                    .shm_port_count(),
                1
            );
        }
    }
}

fn assert_switch_timeout_error(err: UpgradeError) {
    match err {
        UpgradeError::SwitchUpgrade(SwitchUpgradeError::Ring(RingError::Io(io_err)))
            if matches!(
                io_err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) => {}
        other => panic!("expected switch socket timeout error, got {other:?}"),
    }
}

#[test]
fn standby_prepare_propagates_handover_timeout_to_switch_socket() {
    let cfg = test_net_config();
    let worker_id = 80;
    let region_id = 3;
    let tunnel_key = [0x77; 32];

    let (active_handover_sock, standby_handover_sock) = UnixStream::pair().unwrap();
    let (active_switch_sock, standby_switch_sock) = UnixStream::pair().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();

    let timeout = Duration::from_millis(150);
    standby_handover_sock
        .set_read_timeout(Some(timeout))
        .unwrap();
    standby_handover_sock
        .set_write_timeout(Some(timeout))
        .unwrap();

    let envelope = HandoverEnvelope {
        worker_id,
        lease_term: LeaseTerm(1),
        highest_leader_term: LeaderTerm(1),
        worker_binary_version: 2026_1130,
        listen_fd_count: 1,
        standby_switch_fd_count: 1,
        jobs: Vec::new(),
    };
    let fds = [listener.as_fd(), standby_switch_sock.as_fd()];
    send_handover_request(&active_handover_sock, &envelope, &fds).unwrap();
    drop(standby_switch_sock);

    // Keep `active_switch_sock` open without sending Phase 1 prepare.
    let started = Instant::now();
    let err = match StandbyHandoverSession::prepare(
        &standby_handover_sock,
        Some((&cfg, worker_id, region_id, tunnel_key)),
    ) {
        Ok(_) => panic!("standby prepare must time out when active stalls"),
        Err(err) => err,
    };
    let elapsed = started.elapsed();

    assert_switch_timeout_error(err);
    assert!(
        elapsed >= timeout && elapsed < Duration::from_secs(2),
        "expected prepare timeout near {timeout:?}, took {elapsed:?}"
    );

    drop(active_switch_sock);
}

#[test]
fn standby_commit_refreshes_handover_timeout_on_switch_socket() {
    let cfg = test_net_config();
    let worker_id = 81;
    let region_id = 3;
    let tunnel_key = [0x88; 32];

    let active_net =
        WorkerNet::start(&cfg, worker_id, region_id, tunnel_key).expect("start active WorkerNet");

    let (active_handover_sock, standby_handover_sock) = UnixStream::pair().unwrap();
    let (active_switch_sock, standby_switch_sock) = UnixStream::pair().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();

    // Start with a generous timeout during Phase 1 prepare, then shorten it before Phase 2 commit
    // to verify `accept_and_commit` refreshes timeouts onto `switch_sock`.
    standby_handover_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    standby_handover_sock
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let envelope = HandoverEnvelope {
        worker_id,
        lease_term: LeaseTerm(2),
        highest_leader_term: LeaderTerm(2),
        worker_binary_version: 2026_1130,
        listen_fd_count: 1,
        standby_switch_fd_count: 1,
        jobs: Vec::new(),
    };
    let fds = [listener.as_fd(), standby_switch_sock.as_fd()];
    send_handover_request(&active_handover_sock, &envelope, &fds).unwrap();
    drop(standby_switch_sock);

    let standby_cfg = cfg.clone();
    let commit_timeout = Duration::from_millis(150);
    let standby_thread = thread::spawn(move || {
        let session = StandbyHandoverSession::prepare(
            &standby_handover_sock,
            Some((&standby_cfg, worker_id, region_id, tunnel_key)),
        )
        .expect("standby prepare");

        standby_handover_sock
            .set_read_timeout(Some(commit_timeout))
            .unwrap();
        standby_handover_sock
            .set_write_timeout(Some(commit_timeout))
            .unwrap();

        let started = Instant::now();
        let err = match session.accept_and_commit(
            &standby_handover_sock,
            std::process::id(),
            2026_1201,
        ) {
            Ok(_) => panic!("standby commit must time out when active stalls"),
            Err(err) => err,
        };
        (err, started.elapsed())
    });

    active_net
        .prepare_live_upgrade(&active_switch_sock)
        .expect("active Phase 1 prepare");
    let ack = recv_handover_ack(&active_handover_sock).expect("receive accepted ack");
    assert!(matches!(ack, HandoverAck::Accepted { .. }));

    // Hold `active_switch_sock` open without sending Phase 2 commit until standby times out.
    let (err, elapsed) = standby_thread.join().expect("join standby thread");
    assert_switch_timeout_error(err);
    assert!(
        elapsed >= commit_timeout && elapsed < Duration::from_secs(2),
        "expected commit timeout near {commit_timeout:?}, took {elapsed:?}"
    );

    drop(active_switch_sock);
    active_net.stop();
}
