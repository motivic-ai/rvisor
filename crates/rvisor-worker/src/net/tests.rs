use std::ffi::OsString;
use std::io::Read;
use std::net::UdpSocket;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::time::Duration;

use rvisor_worker_switch::{
    CidrProto, CidrRule, InMemoryNicPort, MovedPayload, NetPolicySpec, NicFrame, NonceGenerator,
    PortRange, RuleAction, TunnelCrypto, TunnelFlags, TunnelHeader, TunnelMessageType,
    WardenShmNicHandle, build_ipv4_udp_packet, decode_tunnel_datagram, encode_moved_frame,
    encode_tunnel_datagram, intra_region_mac_key,
};

use super::*;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(label: &str) -> TempDir {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-worker-net-{label}-{}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(2));
    }
    pred()
}

#[test]
fn the_nic_goes_only_to_the_warden_pid_the_worker_started() {
    let tmp = temp_dir("peer");
    let net = WorkerNet::start(&NetConfig::default(), 1, 0, [7; 32]).unwrap();
    let path = tmp.0.join("w.nic");
    let listener = UnixListener::bind(&path).unwrap();
    let lease = Instant::now() + Duration::from_secs(60);
    let me = std::process::id();

    let err = net
        .attach(
            JobId::new(1, 1),
            None,
            0,
            [0; 4],
            PlacementEpoch(1),
            lease,
            &path,
            me + 1,
            None,
        )
        .unwrap_err();
    assert!(err.contains("not by the warden"), "{err}");
    let (mut impostor, _) = listener.accept().unwrap();
    impostor
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert_eq!(
        impostor.read(&mut [0u8; 64]).unwrap(),
        0,
        "no NIC to an impostor"
    );

    net.attach(
        JobId::new(1, 2),
        None,
        0,
        [0; 4],
        PlacementEpoch(1),
        lease,
        &path,
        me,
        None,
    )
    .unwrap();
    let (warden, _) = listener.accept().unwrap();
    WardenShmNicHandle::attach_from_peer_default(&warden).expect("NIC for the warden");
    net.detach(JobId::new(1, 2));
    net.stop();
}

#[test]
fn a_full_accept_queue_fails_the_attach_by_the_deadline() {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

    let tmp = temp_dir("queue");
    let net = WorkerNet::start(&NetConfig::default(), 1, 0, [7; 32]).unwrap();
    let path = tmp.0.join("w.nic");
    let listener = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    rustix::net::bind(&listener, &SocketAddrUnix::new(&path).unwrap()).unwrap();
    rustix::net::listen(&listener, 1).unwrap();
    let mut queued = Vec::new();
    loop {
        match connect_by(&path, Instant::now()) {
            Ok(s) => {
                queued.push(s);
                assert!(queued.len() < 100, "the accept queue never filled");
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("unexpected connect error while filling accept queue: {e}"),
        }
    }

    let start = Instant::now();
    let lease = start + Duration::from_secs(60);
    let job = JobId::new(1, 3);
    let err = net
        .attach(
            job,
            None,
            0,
            [0; 4],
            PlacementEpoch(1),
            lease,
            &path,
            std::process::id(),
            None,
        )
        .unwrap_err();
    let took = start.elapsed();
    assert!(err.contains("connect warden NIC socket"), "{err}");
    assert!(
        took >= NIC_HANDOVER_TIMEOUT && took < NIC_HANDOVER_TIMEOUT + Duration::from_secs(5),
        "attach took {took:?}"
    );
    assert!(net.lock_attached().is_empty());
    assert_eq!(net.switch.registered_sandbox_count(), 0);
    drop(queued);
    drop(listener);
    net.stop();
}

#[test]
fn host_egress_uplink_attaches_and_stops_cleanly() {
    let cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        egress_uplink_allow: vec!["127.0.0.1/32".parse().unwrap()],
        egress_uplink_deny: vec!["10.0.0.0/8".parse().unwrap()],
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&cfg, 1, 0, [9; 32]).unwrap();
    let uplink = net
        .uplink
        .lock()
        .unwrap()
        .as_ref()
        .expect("host uplink attached")
        .clone();
    assert!(uplink.stats().running);
    net.stop();
    // Once both `WorkerNet` and the local `Arc` drop, the gateway thread stops and joins.
    drop(net);
    assert!(Arc::strong_count(&uplink) == 1);
    drop(uplink);
}

#[test]
fn each_job_is_registered_on_its_own_network_with_its_environment_and_meshes() {
    let tmp = temp_dir("private-net");
    let lease = Instant::now() + Duration::from_secs(60);
    let me = std::process::id();
    let cfg = NetConfig {
        egress_blocks: (0..3)
            .map(|i| ("203.0.113.7".parse().unwrap(), 1024 + 64 * i, 64))
            .collect(),
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&cfg, 1, 0, [13; 32]).unwrap();
    let mesh = rvisor_protocol::MESH_ID_BIT | 5;

    let alone = JobId::new(1, 20);
    let member = JobId::new(1, 21);
    let mut wardens = Vec::new();
    for (job, environment_id, mesh_ids) in [(alone, 0, [0; 4]), (member, 3, [mesh, 0, 0, 0])] {
        let path = tmp.0.join(format!("w-{}.nic", job.sequence));
        let listener = UnixListener::bind(&path).unwrap();
        net.attach(
            job,
            Some(9),
            environment_id,
            mesh_ids,
            PlacementEpoch(1),
            lease,
            &path,
            me,
            None,
        )
        .unwrap();
        let (warden, _) = listener.accept().unwrap();
        wardens.push(WardenShmNicHandle::attach_from_peer_default(&warden).unwrap());
    }

    let switch = net.switch();
    for job in [alone, member] {
        let state = switch.export_sandbox_state(job).unwrap();
        assert_eq!(state.tenant_id, 9);
        assert_eq!(Some(state.network_id), job.private_network_id());
    }
    assert_eq!(switch.environment_id(alone), Some(0));
    assert_eq!(switch.mesh_memberships(alone), Some(MeshSet::EMPTY));
    assert_eq!(switch.environment_id(member), Some(3));
    assert_eq!(
        switch.mesh_memberships(member),
        Some(MeshSet::new(&[mesh]).unwrap())
    );

    // Refused before anything is taken: a job id with no network id, a mesh id that is
    // not one.
    let blocks = net.free_egress_block_count();
    assert_eq!(blocks, 1);
    let path = tmp.0.join("refused.nic");
    for (job, mesh_ids, expected) in [
        (JobId::new(1, 1 << 47), [0; 4], "no private network id"),
        (JobId::new(1, 22), [5, 0, 0, 0], "invalid mesh memberships"),
    ] {
        let err = net
            .attach(
                job,
                Some(9),
                0,
                mesh_ids,
                PlacementEpoch(1),
                lease,
                &path,
                me,
                None,
            )
            .unwrap_err();
        assert!(err.contains(expected), "{err}");
    }
    assert_eq!(net.free_egress_block_count(), blocks);
    assert_eq!(net.attached_sandbox_count(), 2);

    net.detach(alone);
    net.detach(member);
    net.stop();
}

#[test]
fn attach_without_policy_keeps_worker_default() {
    let tmp = temp_dir("policy-none");
    let lease = Instant::now() + Duration::from_secs(60);
    let me = std::process::id();

    for (i, cfg) in [
        NetConfig::default(),
        NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_uplink_allow: vec!["127.0.0.1/32".parse().unwrap()],
            ..NetConfig::default()
        },
    ]
    .into_iter()
    .enumerate()
    {
        let net = WorkerNet::start(&cfg, 1, 0, [11; 32]).unwrap();
        let expected = net.sandbox_egress_policy();
        assert_eq!(net.select_egress_policy(None).unwrap(), expected);

        let path = tmp.0.join(format!("w-{i}.nic"));
        let listener = UnixListener::bind(&path).unwrap();
        let job = JobId::new(1, 10 + i as u64);
        net.attach(
            job,
            None,
            0,
            [0; 4],
            PlacementEpoch(1),
            lease,
            &path,
            me,
            None,
        )
        .unwrap();
        let (warden, _) = listener.accept().unwrap();
        let _handle = WardenShmNicHandle::attach_from_peer_default(&warden).unwrap();

        let state = net.switch().export_sandbox_state(job).unwrap();
        assert_eq!(state.policy_digest, expected.digest());
        net.detach(job);
        net.stop();
    }
}

#[test]
fn attach_with_policy_under_host_uplink_enforces_job_policy_without_widening() {
    let tmp = temp_dir("policy-host");
    let cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        egress_uplink_allow: vec!["127.0.0.1/32".parse().unwrap()],
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&cfg, 1, 0, [12; 32]).unwrap();

    let udp_sink = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp_sink
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let allowed_port = udp_sink.local_addr().unwrap().port();
    let denied_port = if allowed_port == u16::MAX {
        allowed_port - 1
    } else {
        allowed_port + 1
    };

    let spec = NetPolicySpec {
        default_action: RuleAction::Deny,
        allow_http_host_on_port_80: false,
        cidr_rules: vec![
            CidrRule::allow(IpCidr::v4(Ipv4Addr::LOCALHOST, 32))
                .with_proto(CidrProto::Udp)
                .with_ports(PortRange {
                    lo: allowed_port,
                    hi: allowed_port,
                }),
        ],
        domain_rules: Vec::new(),
    };
    let bytes = spec.encode().unwrap();
    let expected = spec.compile();
    assert_eq!(net.select_egress_policy(Some(&bytes)).unwrap(), expected);
    assert_ne!(expected.digest(), net.sandbox_egress_policy().digest());

    let path = tmp.0.join("w.nic");
    let listener = UnixListener::bind(&path).unwrap();
    let lease = Instant::now() + Duration::from_secs(60);
    let me = std::process::id();
    let job = JobId::new(1, 20);
    net.attach(
        job,
        None,
        0,
        [0; 4],
        PlacementEpoch(1),
        lease,
        &path,
        me,
        Some(&bytes),
    )
    .unwrap();
    let (warden, _) = listener.accept().unwrap();
    let mut nic = WardenShmNicHandle::attach_from_peer_default(&warden).unwrap();

    let state = net.switch().export_sandbox_state(job).unwrap();
    assert_eq!(state.policy_digest, expected.digest());

    // 127.0.0.1 is in `egress_uplink_allow`, so it passes protected-range checks,
    // yet a port outside the job's spec must still be dropped by the job's policy.
    let denied_pkt = build_ipv4_udp_packet(
        SANDBOX_LOCAL_IPV4,
        Ipv4Addr::LOCALHOST,
        40_000,
        denied_port,
        b"no",
    );
    nic.tx_send(&NicFrame::new_ip(denied_pkt)).unwrap();
    assert!(
        wait_until(Duration::from_secs(2), || {
            net.switch().stats().egress_policy_drops == 1
        }),
        "denied UDP packet was not dropped by job policy: {:?}",
        net.switch().stats()
    );

    let allowed_pkt = build_ipv4_udp_packet(
        SANDBOX_LOCAL_IPV4,
        Ipv4Addr::LOCALHOST,
        40_001,
        allowed_port,
        b"ok",
    );
    nic.tx_send(&NicFrame::new_ip(allowed_pkt)).unwrap();
    let mut buf = [0u8; 32];
    let n = udp_sink
        .recv(&mut buf)
        .expect("allowed UDP packet reaches loopback listener");
    assert_eq!(&buf[..n], b"ok");
    assert_eq!(net.switch().stats().egress_policy_drops, 1);

    net.detach(job);
    net.stop();
}

#[test]
fn attach_with_policy_under_no_uplink_installs_deny_all() {
    let tmp = temp_dir("policy-no-uplink");
    let net = WorkerNet::start(&NetConfig::default(), 1, 0, [13; 32]).unwrap();

    let spec = NetPolicySpec {
        default_action: RuleAction::Allow,
        allow_http_host_on_port_80: false,
        cidr_rules: Vec::new(),
        domain_rules: Vec::new(),
    };
    let bytes = spec.encode().unwrap();
    assert_eq!(
        net.select_egress_policy(Some(&bytes)).unwrap(),
        EgressPolicy::deny_all()
    );

    let path = tmp.0.join("w.nic");
    let listener = UnixListener::bind(&path).unwrap();
    let lease = Instant::now() + Duration::from_secs(60);
    let me = std::process::id();
    let job = JobId::new(1, 30);
    net.attach(
        job,
        None,
        0,
        [0; 4],
        PlacementEpoch(1),
        lease,
        &path,
        me,
        Some(&bytes),
    )
    .unwrap();
    let (warden, _) = listener.accept().unwrap();
    let _handle = WardenShmNicHandle::attach_from_peer_default(&warden).unwrap();

    let state = net.switch().export_sandbox_state(job).unwrap();
    assert_eq!(state.policy_digest, EgressPolicy::deny_all().digest());
    assert_ne!(state.policy_digest, spec.compile().digest());

    net.detach(job);
    net.stop();
}

#[test]
fn attach_with_invalid_policy_fails_without_taking_block_or_touching_socket() {
    let tmp = temp_dir("policy-invalid");
    let lease = Instant::now() + Duration::from_secs(60);
    let me = std::process::id();

    for (i, mode) in [EgressUplinkMode::None, EgressUplinkMode::Host]
        .into_iter()
        .enumerate()
    {
        let cfg = NetConfig {
            egress_uplink: mode,
            egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&cfg, 1, 0, [14; 32]).unwrap();
        assert_eq!(net.attached_sandbox_count(), 0);
        assert_eq!(net.free_egress_block_count(), 1);

        let path = tmp.0.join(format!("w-{i}.nic"));
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let err = net
            .attach(
                JobId::new(1, 40 + i as u64),
                None,
                0,
                [0; 4],
                PlacementEpoch(1),
                lease,
                &path,
                me,
                Some(b"not-a-policy"),
            )
            .unwrap_err();
        assert!(
            err.starts_with("invalid network policy: "),
            "unexpected error: {err}"
        );
        assert_eq!(net.attached_sandbox_count(), 0);
        assert_eq!(net.switch().registered_sandbox_count(), 0);
        assert_eq!(net.free_egress_block_count(), 1);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "invalid policy must fail before connecting to warden socket"
        );

        net.stop();
    }
}

#[test]
fn tunnel_addr_reports_bound_port_from_tunnel_bind() {
    let cfg = NetConfig {
        tunnel_bind: "127.0.0.1:0".parse().unwrap(),
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&cfg, 1, 0, [15; 32]).unwrap();
    let addr = net.tunnel_addr();
    assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_ne!(addr.port(), 0);
    net.stop();

    // Binding to an already-occupied port fails, confirming `cfg.tunnel_bind` is used.
    let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
    let busy_cfg = NetConfig {
        tunnel_bind: occupied.local_addr().unwrap(),
        ..NetConfig::default()
    };
    assert!(WorkerNet::start(&busy_cfg, 1, 0, [15; 32]).is_err());
    drop(occupied);
}

#[test]
fn bind_then_start_preserves_tunnel_addr_and_receives_datagrams() {
    let cfg = NetConfig {
        tunnel_bind: "127.0.0.1:0".parse().unwrap(),
        ..NetConfig::default()
    };
    let bound = WorkerNet::bind(&cfg).unwrap();
    let bound_addr = bound.tunnel_addr();
    assert_eq!(bound_addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_ne!(bound_addr.port(), 0);

    // Sent before the switch exists: it waits in the socket's receive buffer.
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    sender.send_to(b"not-a-tunnel-frame", bound_addr).unwrap();

    let region_id = 3;
    let tunnel_key = [0x42; 32];
    let net = bound.start(&cfg, 1, region_id, tunnel_key).unwrap();
    assert_eq!(net.tunnel_addr(), bound_addr);

    assert!(
        wait_until(Duration::from_secs(5), || {
            net.switch().stats().crypto_auth_drops == 1
        }),
        "switch did not observe unauthenticated datagram at {bound_addr}: {:?}",
        net.switch().stats()
    );

    // A valid tunnel datagram signed with `tunnel_key` also reaches the switch.
    let crypto = TunnelCrypto {
        inter_region_key: tunnel_key,
        inter_region_key_id: 0,
        intra_region_key: None,
    };
    let nonce_gen = NonceGenerator::new();
    let hdr = TunnelHeader::unknown_sandbox(
        JobId::new(1, 99),
        0,
        PlacementEpoch(1),
        region_id.wrapping_add(1),
        region_id,
    );
    let datagram = encode_tunnel_datagram(hdr, &[], &crypto, &nonce_gen).unwrap();
    sender.send_to(&datagram, bound_addr).unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            net.switch().stats().tunnel_rx_datagrams == 1
        }),
        "switch did not observe authenticated tunnel datagram at {bound_addr}: {:?}",
        net.switch().stats()
    );
    assert_eq!(net.switch().stats().crypto_auth_drops, 1);

    net.stop();
}

const REGION: u16 = 3;
const CLUSTER_KEY: [u8; 32] = [0x42; 32];
const TUNNEL_JOB: JobId = JobId::new(1, 99);

fn peer_crypto(intra_region_key: Option<[u8; 32]>) -> TunnelCrypto {
    TunnelCrypto {
        inter_region_key: [0; 32],
        inter_region_key_id: 0,
        intra_region_key,
    }
}

fn tunnel_packet() -> Vec<u8> {
    build_ipv4_udp_packet(
        Ipv4Addr::LOCALHOST,
        SANDBOX_LOCAL_IPV4,
        4000,
        5000,
        b"hello",
    )
}

fn send_peer_data(net: &WorkerNet, key: Option<[u8; 32]>) {
    let payload = tunnel_packet();
    let header = TunnelHeader::data(
        TUNNEL_JOB,
        0,
        PlacementEpoch(1),
        REGION,
        REGION,
        TunnelFlags::NONE,
        payload.len() as u32,
    );
    let wire = encode_tunnel_datagram(header, &payload, &peer_crypto(key), &NonceGenerator::new())
        .unwrap();
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    peer.send_to(&wire, net.tunnel_addr()).unwrap();
}

fn assert_tunnel_counts(net: &WorkerNet, received: u64, auth_drops: u64) {
    assert!(wait_until(Duration::from_secs(5), || {
        let stats = net.switch().stats();
        stats.tunnel_rx_datagrams + stats.crypto_auth_drops > 0
    }));
    let stats = net.switch().stats();
    assert_eq!(stats.tunnel_rx_datagrams, received);
    assert_eq!(stats.crypto_auth_drops, auth_drops);
}

#[test]
fn same_region_unsigned_data_is_dropped() {
    let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
    send_peer_data(&net, None);
    assert_tunnel_counts(&net, 0, 1);
}

#[test]
fn same_region_data_signed_with_derived_key_is_received() {
    let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
    send_peer_data(&net, Some(intra_region_mac_key(&CLUSTER_KEY)));
    assert_tunnel_counts(&net, 1, 0);
}

#[test]
fn same_region_data_signed_with_raw_tunnel_key_is_dropped() {
    let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
    send_peer_data(&net, Some(CLUSTER_KEY));
    assert_tunnel_counts(&net, 0, 1);
}

#[test]
fn same_region_data_signed_with_wrong_key_is_dropped() {
    let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
    send_peer_data(&net, Some([0x43; 32]));
    assert_tunnel_counts(&net, 0, 1);
}

fn move_job_with_queued_packet(net: &WorkerNet, job_id: JobId, target: WorkerId, addr: SocketAddr) {
    let (port, _) = InMemoryNicPort::pair(1);
    port.rx_enqueue(NicFrame::new_ip(tunnel_packet())).unwrap();
    net.switch()
        .register_sandbox(SandboxRegistration {
            job_id,
            tenant_id: 0,
            network_id: 0,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .unwrap();
    net.switch()
        .begin_move_out(job_id, 0, target, addr, REGION, PlacementEpoch(2))
        .unwrap();
}

#[test]
fn same_region_unsigned_moved_is_dropped_before_updating_cached_location() {
    let net = WorkerNet::start(&NetConfig::default(), 1, REGION, CLUSTER_KEY).unwrap();
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    move_job_with_queued_packet(&net, TUNNEL_JOB, 2, peer.local_addr().unwrap());
    let original = net.switch().cached_location(TUNNEL_JOB).unwrap();
    let moved = MovedPayload {
        new_worker_id: 3,
        new_epoch: PlacementEpoch(3),
        new_region_id: REGION,
        new_worker_addr: net.tunnel_addr(),
    };
    let wire = encode_moved_frame(TUNNEL_JOB, 0, REGION, REGION, &moved).unwrap();
    peer.send_to(&wire, net.tunnel_addr()).unwrap();
    assert_tunnel_counts(&net, 0, 1);
    assert_eq!(net.switch().stats().moved_control_received, 0);
    assert_eq!(net.switch().cached_location(TUNNEL_JOB), Some(original));
}

#[test]
fn same_region_workers_sign_outbound_data_and_receive_in_both_directions() {
    let cfg = NetConfig::default();
    let first = WorkerNet::start(&cfg, 1, REGION, CLUSTER_KEY).unwrap();
    let socket = UdpSocket::bind(cfg.tunnel_bind).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    move_job_with_queued_packet(&first, TUNNEL_JOB, 2, socket.local_addr().unwrap());

    let mut buf = [0; 256];
    let (len, source) = socket.peek_from(&mut buf).unwrap();
    assert_eq!(source, first.tunnel_addr());
    let wire = &buf[..len];
    assert!(
        TunnelHeader::decode(wire)
            .unwrap()
            .flags
            .contains(TunnelFlags::AUTHENTICATED)
    );
    let (header, payload) = decode_tunnel_datagram(
        wire,
        REGION,
        &peer_crypto(Some(intra_region_mac_key(&CLUSTER_KEY))),
    )
    .unwrap();
    assert_eq!(header.msg_type, TunnelMessageType::Data);
    assert_eq!(header.job_id, TUNNEL_JOB);
    assert_eq!(payload, tunnel_packet());

    let bound = BoundWorkerNet {
        transport: UdpTunnelTransport::from_socket(socket).unwrap(),
        api_configs: None,
    };
    let second = bound.start(&cfg, 2, REGION, CLUSTER_KEY).unwrap();
    assert_tunnel_counts(&second, 1, 0);
    move_job_with_queued_packet(&second, JobId::new(1, 100), 1, first.tunnel_addr());
    assert_tunnel_counts(&first, 1, 0);
}

/// False when the released address stayed taken: another process can bind an ephemeral port
/// the moment it is free (#2553).
fn second_bind_fails_and_drop_frees_the_address() -> bool {
    let first = WorkerNet::bind(&NetConfig::default()).unwrap();
    let addr = first.tunnel_addr();
    assert_ne!(addr.port(), 0);

    let fixed_cfg = NetConfig {
        tunnel_bind: addr,
        ..NetConfig::default()
    };
    let Err(err) = WorkerNet::bind(&fixed_cfg) else {
        panic!("second bind on occupied tunnel address {addr} must fail");
    };
    assert!(
        err.to_string()
            .starts_with(&format!("switch tunnel bind {addr}: ")),
        "unexpected bind error: {err}"
    );

    // Dropping `BoundWorkerNet` without starting closes the socket. A child another test
    // forked just before holds a copy until its exec, so the address frees a moment later.
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match WorkerNet::bind(&fixed_cfg) {
            Ok(rebound) => {
                assert_eq!(rebound.tunnel_addr(), addr);
                return true;
            }
            Err(_) if Instant::now() >= deadline => return false,
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

#[test]
fn bind_twice_on_same_address_fails_and_drop_closes_socket() {
    assert!(
        (0..3).any(|_| second_bind_fails_and_drop_frees_the_address()),
        "dropping BoundWorkerNet without start must close socket"
    );
}

#[test]
fn warden_nic_args_includes_net_policy_enforced_only_when_enabled() {
    let ctrl = Path::new("/tmp/rvisor-test-w.sock");
    assert_eq!(
        warden_nic_args(true, ctrl),
        vec![
            OsString::from("--nic-socket"),
            OsString::from("/tmp/rvisor-test-w.nic"),
            OsString::from("--net-policy-enforced"),
        ]
    );
    assert!(warden_nic_args(false, ctrl).is_empty());
}

#[test]
fn standby_prepare_pre_spawns_host_uplink_and_cleans_up_on_abort_and_commit() {
    let cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        egress_uplink_allow: vec!["127.0.0.1/32".parse().unwrap()],
        ..NetConfig::default()
    };
    let key = [0x42; 32];
    let active = WorkerNet::start(&cfg, 10, 1, key).unwrap();

    // Abort path: pre-spawned switch thread + host uplink are stopped and joined on abort.
    {
        let (tx, rx) = UnixStream::pair().unwrap();
        active.prepare_live_upgrade(&tx).unwrap();
        let standby = StandbyWorkerNet::prepare_from_peer(&cfg, 10, 1, key, &rx).unwrap();
        assert!(standby.prepared_switch_thread.is_some());
        let (uplink, _) = standby
            .prepared_uplink
            .as_ref()
            .expect("host uplink pre-spawned in Phase 1");
        assert!(uplink.is_running());
        let uplink_clone = Arc::clone(uplink);
        standby.abort();
        assert!(!uplink_clone.is_running());
    }

    // Commit path: pre-spawned uplink binds to committed switch and stays running.
    {
        let (tx, rx) = UnixStream::pair().unwrap();
        active.prepare_live_upgrade(&tx).unwrap();
        let standby = StandbyWorkerNet::prepare_from_peer(&cfg, 10, 1, key, &rx).unwrap();
        let anchor = standby.import_anchor();
        let commit_thread = thread::spawn(move || standby.commit_from_peer(&rx, anchor));
        active.commit_live_upgrade(&tx).unwrap();
        let (new_net, left_out) = commit_thread.join().unwrap().unwrap();
        assert!(left_out.is_empty());
        let uplink = new_net
            .uplink
            .lock()
            .unwrap()
            .as_ref()
            .expect("host uplink transferred to committed WorkerNet")
            .clone();
        assert!(uplink.is_running());
        new_net.stop();
        assert!(!uplink.is_running());
    }
}

#[test]
fn standby_prepare_fault_injection_fails_phase1_leaving_active_intact() {
    let cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        ..NetConfig::default()
    };
    let key = [0x43; 32];
    let active = WorkerNet::start(&cfg, 11, 1, key).unwrap();

    for fault in [
        StandbyNetPrepareFault::FailUplinkPrepare,
        StandbyNetPrepareFault::FailSwitchThreadSpawn,
    ] {
        let (tx, rx) = UnixStream::pair().unwrap();
        active.prepare_live_upgrade(&tx).unwrap();
        let err = match StandbyWorkerNet::prepare_from_peer_with_fault(&cfg, 11, 1, key, &rx, fault)
        {
            Ok(_) => panic!("expected injected Phase 1 fault {fault:?} to fail"),
            Err(err) => err,
        };
        assert!(
            matches!(err, SwitchUpgradeError::Switch(SwitchError::Io(_))),
            "unexpected error for {fault:?}: {err:?}"
        );
    }

    active.stop();
}
