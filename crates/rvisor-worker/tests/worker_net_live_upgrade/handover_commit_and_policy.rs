use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker::live_upgrade::{
    HandoverAck, StandbyHandoverSession, WorkerUpgradeCoordinator, WorkerUpgradeState,
};
use rvisor_worker::net::{EgressUplinkMode, NetConfig, WorkerNet};
use rvisor_worker_switch::{
    CidrProto, CidrRule, EgressPolicy, IpCidr, NetPolicySpec, NonceGenerator, PortRange,
    RuleAction, TunnelCrypto, TunnelFlags, TunnelHeader, encode_tunnel_datagram,
    intra_region_mac_key,
};

use crate::harness::{
    TempDirGuard, attach_live_sandbox, deterministic_bytes, edge_socket, establish_tcp,
    sample_envelope, send_edge_syn, send_test_tunnel_datagram, test_net_config, transfer_stream,
    wait_until,
};

fn send_same_region_tunnel_datagram(dst: SocketAddr, region_id: u16, mac_key: Option<[u8; 32]>) {
    let crypto = TunnelCrypto {
        inter_region_key: [0; 32],
        inter_region_key_id: 0,
        intra_region_key: mac_key,
    };
    let hdr = TunnelHeader::unknown_sandbox(
        JobId::new(9, 999),
        42,
        PlacementEpoch(1),
        region_id,
        region_id,
    );
    let datagram = encode_tunnel_datagram(hdr, &[], &crypto, &NonceGenerator::new())
        .expect("encode same-region tunnel datagram");
    UdpSocket::bind("127.0.0.1:0")
        .expect("bind test tunnel sender")
        .send_to(&datagram, dst)
        .expect("send same-region tunnel datagram");
}

#[test]
fn live_tcp_stream_survives_worker_and_switch_live_upgrade_zero_drop() {
    let tmp = TempDirGuard::new("commit");
    let edge = edge_socket();
    let cfg = NetConfig {
        edge_addrs: vec![edge.local_addr().unwrap()],
        ..test_net_config()
    };
    let worker_id = 77;
    let region_id = 3;
    let tunnel_key = [0x55; 32];

    let active_net =
        WorkerNet::start(&cfg, worker_id, region_id, tunnel_key).expect("start active WorkerNet");
    let tunnel_addr = active_net.tunnel_addr();
    assert_ne!(tunnel_addr.port(), 0);
    assert_eq!(active_net.free_egress_block_count(), 3);

    let lease = Instant::now() + Duration::from_secs(60);
    let job_a = JobId::new(1, 101);
    let job_b = JobId::new(1, 102);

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
    assert_eq!(active_net.attached_sandbox_count(), 2);
    assert_eq!(active_net.free_egress_block_count(), 1);

    // Establish a live IPv6 TCP stream between sandbox A and sandbox B and exchange data
    // through the active worker's switch.
    let (client_sock, server_sock) = establish_tcp(&sb_a, &sb_b, 8080);

    let pre_ab = deterministic_bytes(1, 32 * 1024);
    assert_eq!(
        transfer_stream(&sb_a, client_sock, &sb_b, server_sock, &pre_ab),
        pre_ab
    );
    let pre_ba = deterministic_bytes(2, 16 * 1024);
    assert_eq!(
        transfer_stream(&sb_b, server_sock, &sb_a, client_sock, &pre_ba),
        pre_ba
    );

    // Prepare worker handover sockets + dummy listener FD + 2 job control FDs.
    let (active_handover_sock, standby_handover_sock) = UnixStream::pair().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (job_a_ctl, _job_a_peer) = UnixStream::pair().unwrap();
    let (job_b_ctl, _job_b_peer) = UnixStream::pair().unwrap();
    let envelope = sample_envelope(worker_id, job_a, job_b);

    let mut standby_cfg = cfg.clone();
    // Matches a live upgrade where the standby carries the same explicit `--net-tunnel-bind`
    // as the active worker: `prepare_from_peer` must inherit the socket rather than re-bind.
    standby_cfg.tunnel_bind = tunnel_addr;
    let standby_thread = thread::spawn(move || {
        let session = StandbyHandoverSession::prepare(
            &standby_handover_sock,
            Some((&standby_cfg, worker_id, region_id, tunnel_key)),
        )
        .expect("standby prepare");

        assert_eq!(session.envelope.standby_switch_fd_count, 1);
        assert_eq!(session.listen_fds.len(), 1);
        assert_eq!(session.job_fds.len(), 2);
        let standby_net = session.standby_net().expect("standby switch prepared");
        assert_eq!(standby_net.sandbox_count(), 2);
        assert_eq!(standby_net.shm_port_count(), 2);

        session
            .accept_and_commit(&standby_handover_sock, std::process::id(), 2026_1201)
            .expect("standby commit")
    });

    let mut coordinator = WorkerUpgradeCoordinator::new();
    coordinator.begin_upgrade().unwrap();
    let listen_fds = [listener.as_fd()];
    let job_fds = [job_a_ctl.as_fd(), job_b_ctl.as_fd()];

    let outcome = coordinator
        .execute_handover_with_net(
            &active_handover_sock,
            &envelope,
            &listen_fds,
            &job_fds,
            Some(&active_net),
            Duration::from_secs(10),
        )
        .expect("active execute_handover_with_net");

    assert_eq!(coordinator.state(), WorkerUpgradeState::HandedOff);
    assert_eq!(
        outcome.ack,
        HandoverAck::Accepted {
            standby_pid: std::process::id(),
            standby_version: 2026_1201,
        }
    );
    let prep = outcome.switch_prepare.expect("switch prepare summary");
    assert_eq!(prep.sandbox_count, 2);
    assert_eq!(prep.shm_port_count, 2);
    let commit = outcome.switch_commit.expect("switch commit summary");
    assert_eq!(commit.sandbox_count, 2);
    assert_eq!(commit.shm_port_count, 2);

    // Active worker's switch is now stopped and has relinquished all sandboxes.
    assert_eq!(active_net.attached_sandbox_count(), 0);
    assert_eq!(active_net.switch().registered_sandbox_count(), 0);

    let committed = standby_thread.join().expect("join standby thread");
    assert_eq!(committed.listen_fds.len(), 1);
    assert_eq!(committed.job_fds.len(), 2);
    let new_net = committed.net.expect("standby committed WorkerNet");
    assert_eq!(
        new_net.tunnel_addr(),
        tunnel_addr,
        "tunnel address must survive live upgrade unchanged"
    );
    assert_eq!(active_net.switch().stats().tunnel_rx_datagrams, 0);
    assert_eq!(new_net.switch().stats().tunnel_rx_datagrams, 0);
    send_test_tunnel_datagram(tunnel_addr, region_id, tunnel_key);
    assert!(
        wait_until(Duration::from_secs(5), || {
            new_net.switch().stats().tunnel_rx_datagrams == 1
        }),
        "new switch did not receive tunnel datagram at {tunnel_addr}: {:?}",
        new_net.switch().stats()
    );
    assert_eq!(new_net.switch().stats().crypto_auth_drops, 0);
    assert_eq!(active_net.switch().stats().tunnel_rx_datagrams, 0);

    // The old worker goes away: its descriptor closes and the inherited socket keeps working.
    active_net.stop();
    drop(active_net);
    send_test_tunnel_datagram(tunnel_addr, region_id, tunnel_key);
    assert!(
        wait_until(Duration::from_secs(5), || {
            new_net.switch().stats().tunnel_rx_datagrams == 2
        }),
        "new switch did not receive a tunnel datagram after the old worker closed its socket: {:?}",
        new_net.switch().stats()
    );
    assert_eq!(new_net.switch().stats().crypto_auth_drops, 0);

    // The standby switch derives the same MAC key from the join key.
    send_same_region_tunnel_datagram(
        tunnel_addr,
        region_id,
        Some(intra_region_mac_key(&tunnel_key)),
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            new_net.switch().stats().tunnel_rx_datagrams == 3
        }),
        "new switch did not receive a signed same-region datagram: {:?}",
        new_net.switch().stats()
    );
    assert_eq!(new_net.switch().stats().crypto_auth_drops, 0);
    send_same_region_tunnel_datagram(tunnel_addr, region_id, None);
    assert!(
        wait_until(Duration::from_secs(5), || {
            new_net.switch().stats().crypto_auth_drops == 1
        }),
        "new switch did not drop an unsigned same-region datagram: {:?}",
        new_net.switch().stats()
    );
    assert_eq!(new_net.switch().stats().tunnel_rx_datagrams, 3);
    let rx_before = sb_a.pump.stats().rx_frames;
    send_edge_syn(
        &edge,
        &new_net,
        job_a,
        region_id,
        TunnelFlags::EDGE_INGRESS,
        tunnel_key,
    );
    assert!(wait_until(Duration::from_secs(5), || {
        new_net.switch().stats().edge_ingress_delivered == 1
            && sb_a.pump.stats().rx_frames == rx_before + 1
    }));
    assert_eq!(new_net.attached_sandbox_count(), 2);
    assert_eq!(new_net.switch().registered_sandbox_count(), 2);
    assert_eq!(
        new_net.free_egress_block_count(),
        1,
        "inherited sandboxes' egress blocks must be excluded from free pool"
    );

    // Stream multiple rounds of bidirectional TCP payload over the EXACT SAME established
    // TCP connection through the new standby worker's switch: zero drops, zero resets!
    for round in 0u8..4 {
        let ab = deterministic_bytes(10 + round * 2, 32 * 1024);
        assert_eq!(
            transfer_stream(&sb_a, client_sock, &sb_b, server_sock, &ab),
            ab,
            "A->B post-upgrade round {round} mismatch"
        );
        let ba = deterministic_bytes(11 + round * 2, 24 * 1024);
        assert_eq!(
            transfer_stream(&sb_b, server_sock, &sb_a, client_sock, &ba),
            ba,
            "B->A post-upgrade round {round} mismatch"
        );
    }

    // Renew leases on the new worker and confirm traffic keeps flowing.
    new_net.renew(Instant::now() + Duration::from_secs(120));
    let post_renew = deterministic_bytes(99, 8 * 1024);
    assert_eq!(
        transfer_stream(&sb_a, client_sock, &sb_b, server_sock, &post_renew),
        post_renew
    );

    // Detaching inherited sandboxes cleanly closes their SHM rings and returns egress blocks.
    new_net.detach(sb_a.job_id);
    assert_eq!(new_net.attached_sandbox_count(), 1);
    assert_eq!(new_net.free_egress_block_count(), 2);
    assert_eq!(new_net.switch().registered_sandbox_count(), 1);

    new_net.detach(sb_b.job_id);
    assert_eq!(new_net.attached_sandbox_count(), 0);
    assert_eq!(new_net.free_egress_block_count(), 3);
    assert_eq!(new_net.switch().registered_sandbox_count(), 0);

    // Explicitly shut down pumps & switches cleanly.
    drop(sb_a);
    drop(sb_b);
    new_net.stop();
}

#[test]
fn per_job_net_policy_survives_worker_and_switch_live_upgrade() {
    let tmp = TempDirGuard::new("per-job-policy");
    let cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        ..test_net_config()
    };
    let worker_id = 82;
    let region_id = 3;
    let tunnel_key = [0x99; 32];

    let active_net =
        WorkerNet::start(&cfg, worker_id, region_id, tunnel_key).expect("start active WorkerNet");

    let spec = NetPolicySpec {
        default_action: RuleAction::Deny,
        allow_http_host_on_port_80: false,
        cidr_rules: vec![
            CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 443, hi: 443 }),
        ],
        domain_rules: Vec::new(),
    };
    let policy_bytes = spec.encode().expect("encode NetPolicySpec");
    let compiled = spec.compile();
    let worker_wide = EgressPolicy::allow_cidrs(vec![
        IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0),
        IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0),
    ]);
    assert_ne!(
        compiled.digest(),
        worker_wide.digest(),
        "test requires per-job policy digest to differ from worker-wide policy digest"
    );

    let lease = Instant::now() + Duration::from_secs(60);
    let job_policy = JobId::new(4, 401);
    let job_default = JobId::new(4, 402);

    let sb_policy = attach_live_sandbox(
        &active_net,
        tmp.path(),
        job_policy,
        PlacementEpoch(1),
        lease,
        Some(&policy_bytes),
    );
    let sb_default = attach_live_sandbox(
        &active_net,
        tmp.path(),
        job_default,
        PlacementEpoch(1),
        lease,
        None,
    );

    assert_eq!(
        active_net
            .switch()
            .export_sandbox_state(job_policy)
            .expect("export pre-upgrade per-job state")
            .policy_digest,
        compiled.digest()
    );
    assert_eq!(
        active_net
            .switch()
            .export_sandbox_state(job_default)
            .expect("export pre-upgrade default state")
            .policy_digest,
        worker_wide.digest()
    );

    let (active_handover_sock, standby_handover_sock) = UnixStream::pair().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (job_policy_ctl, _job_policy_peer) = UnixStream::pair().unwrap();
    let (job_default_ctl, _job_default_peer) = UnixStream::pair().unwrap();
    let envelope = sample_envelope(worker_id, job_policy, job_default);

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

        session
            .accept_and_commit(&standby_handover_sock, std::process::id(), 2026_1201)
            .expect("standby commit")
    });

    let mut coordinator = WorkerUpgradeCoordinator::new();
    coordinator.begin_upgrade().unwrap();
    let listen_fds = [listener.as_fd()];
    let job_fds = [job_policy_ctl.as_fd(), job_default_ctl.as_fd()];

    let outcome = coordinator
        .execute_handover_with_net(
            &active_handover_sock,
            &envelope,
            &listen_fds,
            &job_fds,
            Some(&active_net),
            Duration::from_secs(10),
        )
        .expect("active execute_handover_with_net");

    assert_eq!(coordinator.state(), WorkerUpgradeState::HandedOff);
    assert!(matches!(outcome.ack, HandoverAck::Accepted { .. }));

    let committed = standby_thread.join().expect("join standby thread");
    let new_net = committed.net.expect("standby committed WorkerNet");

    let new_policy_digest = new_net
        .switch()
        .export_sandbox_state(job_policy)
        .expect("export post-upgrade per-job state")
        .policy_digest;
    assert_eq!(
        new_policy_digest,
        compiled.digest(),
        "per-job policy must survive live upgrade intact"
    );
    assert_ne!(
        new_policy_digest,
        worker_wide.digest(),
        "per-job policy must not fall back to worker-wide policy"
    );

    let new_default_digest = new_net
        .switch()
        .export_sandbox_state(job_default)
        .expect("export post-upgrade default state")
        .policy_digest;
    assert_eq!(
        new_default_digest,
        worker_wide.digest(),
        "default-policy sandbox must keep worker-wide policy after live upgrade"
    );

    new_net.detach(sb_policy.job_id);
    new_net.detach(sb_default.job_id);
    drop(sb_policy);
    drop(sb_default);
    new_net.stop();
    active_net.stop();
}
