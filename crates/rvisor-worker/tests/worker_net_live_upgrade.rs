#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! End-to-end integration tests for `rvisor-worker` live self-upgrade (`U5`) wired to
//! `StandbySwitch` (`WorkerNet` / `StandbyWorkerNet` + `WorkerUpgradeCoordinator`).
//!
//! Verifies:
//! 1. Full two-phase worker + switch handover over `AF_UNIX` `SCM_RIGHTS` with an established
//!    IPv6 TCP stream between two live sandboxes: zero dropped bytes, zero TCP resets, lease
//!    renewal on the new worker, and clean egress-block return + ring close on `detach()`.
//! 2. Atomic rollback on `HandoverAck::Rejected`: standby aborts with zero SHM writes, active
//!    rolls back to `Active` without stopping its switch, and the live TCP stream continues
//!    uninterrupted.
//! 3. Fail-closed rejection on mismatched `tunnel_key` during Phase 1 switch prepare: standby
//!    returns `SwitchUpgradeError::AuthFailed`, rejects handover, active rolls back cleanly to
//!    `Active`, and the live TCP stream continues uninterrupted.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_net::abi::{AF_INET6, Errno};
use rvisor_kernel_net::addr::JobId as NetJobId;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::{CapturedFrame, NicFrameMeta as NetNicMeta, VecTxSink};
use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch};
use rvisor_ring::{NicFrameMeta as RingNicMeta, RingError};
use rvisor_worker::live_upgrade::{
    HandoverAck, HandoverEnvelope, HandoverJobRecord, StandbyHandoverSession, UpgradeError,
    WorkerUpgradeCoordinator, WorkerUpgradeState, recv_handover_ack, send_handover_ack,
    send_handover_request,
};
use rvisor_worker::net::{EgressUplinkMode, NetConfig, StandbyWorkerNet, WorkerNet};
use rvisor_worker_switch::{
    CidrProto, CidrRule, DedicatedIngressIp, EgressPolicy, InMemoryAliasDirectory,
    InMemoryLocationDirectory, InMemoryNicPort, IpCidr, ManualClock, MockUpstreamResolver,
    NetPolicySpec, NicFrame, NonceGenerator, PortRange, RateLimits, RuleAction,
    SandboxRegistration, SharedMemNicPort, ShmNicError, Switch, SwitchConfig, SwitchUpgradeError,
    TunnelCrypto, TunnelFlags, TunnelHeader, UdpTunnelTransport, WardenNicDriver, WardenNicHandle,
    WardenNicPumpConfig, WardenShmNicHandle, WardenShmNicPump, build_ipv4_tcp_packet,
    build_ipv6_tcp_packet, build_ipv6_udp_packet, decode_tunnel_datagram, derive_subkey,
    encode_tunnel_datagram, intra_region_mac_key, tcp_flags,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-worker-net-upgrade-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[inline]
const fn ring_meta_to_net(m: RingNicMeta) -> NetNicMeta {
    NetNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

#[inline]
const fn net_meta_to_ring(m: NetNicMeta) -> RingNicMeta {
    RingNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

struct NetStackNicDriver {
    stack: Arc<NetStack>,
    epoch: Instant,
    pending_tx: Mutex<VecDeque<CapturedFrame>>,
}

impl NetStackNicDriver {
    fn new(stack: Arc<NetStack>) -> Self {
        Self {
            stack,
            epoch: Instant::now(),
            pending_tx: Mutex::new(VecDeque::new()),
        }
    }

    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
}

impl WardenNicDriver for NetStackNicDriver {
    fn process_rx_batch(&self, frames: &[(RingNicMeta, &[u8])]) {
        if frames.is_empty() {
            return;
        }
        let now_us = self.now_us();
        let batch: Vec<(NetNicMeta, &[u8])> = frames
            .iter()
            .map(|&(meta, bytes)| (ring_meta_to_net(meta), bytes))
            .collect();
        let _ = self.stack.process_rx_batch(&batch, now_us);
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(RingNicMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let now_us = self.now_us();
        let mut sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut sink, now_us);

        let mut pending = self.pending_tx.lock().unwrap_or_else(|e| e.into_inner());
        pending.extend(sink.frames);

        let mut emitted = 0usize;
        while let Some(frame) = pending.pop_front() {
            let meta = net_meta_to_ring(frame.meta);
            match emit(meta, &frame.bytes) {
                Ok(()) => emitted += 1,
                Err(_) => {
                    pending.push_front(frame);
                    break;
                }
            }
        }
        emitted
    }

    fn poll_timers(&self) {
        let now_us = self.now_us();
        let _ = self.stack.poll_timers(now_us);
    }

    fn next_timer_wait(&self) -> Option<Duration> {
        Some(Duration::from_millis(5))
    }
}

struct AttachedSandbox {
    job_id: JobId,
    ipv6: Ipv6Addr,
    driver: Arc<NetStackNicDriver>,
    pump: WardenShmNicPump,
}

/// Every sandbox of these tests is in one mesh: a job's home network is its own, so two of
/// them reach each other only through a mesh both are in.
const TEST_MESH: u64 = rvisor_protocol::MESH_ID_BIT | 1;

fn attach_live_sandbox(
    net: &WorkerNet,
    tmp: &Path,
    job_id: JobId,
    epoch: PlacementEpoch,
    lease_deadline: Instant,
    net_policy: Option<&[u8]>,
) -> AttachedSandbox {
    let sock_path = tmp.join(format!("warden-{}-{}.nic", job_id.shard, job_id.sequence));
    let listener = UnixListener::bind(&sock_path).expect("bind warden nic socket");
    let me = std::process::id();

    let accept_thread = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept worker nic connection");
        WardenShmNicHandle::attach_from_peer_default(&stream).expect("attach shm nic handle")
    });

    net.attach(
        job_id,
        None,
        0,
        [TEST_MESH, 0, 0, 0],
        epoch,
        lease_deadline,
        &sock_path,
        me,
        net_policy,
    )
    .expect("WorkerNet::attach");
    let handle = accept_thread.join().expect("join warden accept thread");

    let stack = Arc::new(NetStack::new_default(NetJobId::new(
        job_id.shard,
        job_id.sequence,
    )));
    let driver = Arc::new(NetStackNicDriver::new(Arc::clone(&stack)));
    let pump = WardenShmNicPump::spawn(
        handle,
        Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .expect("spawn WardenShmNicPump");

    AttachedSandbox {
        job_id,
        ipv6: net.sandbox_ipv6(job_id),
        driver,
        pump,
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(1));
    }
    pred()
}

fn establish_tcp(
    client: &AttachedSandbox,
    server: &AttachedSandbox,
    server_port: u16,
) -> (TcpSocketId, TcpSocketId) {
    let listen_sock = server.driver.stack.tcp_socket(AF_INET6).unwrap();
    let bind_addr = NetSocketAddr::v6(server.ipv6.octets(), server_port);
    server
        .driver
        .stack
        .tcp_bind(listen_sock, bind_addr)
        .unwrap();
    server.driver.stack.tcp_listen(listen_sock, 16).unwrap();

    let client_sock = client.driver.stack.tcp_socket(AF_INET6).unwrap();
    let _ = client
        .driver
        .stack
        .tcp_connect(client_sock, bind_addr, client.driver.now_us())
        .unwrap();
    client.pump.wake_tx();

    let mut accepted = None;
    let ok = wait_until(Duration::from_secs(5), || {
        if accepted.is_none()
            && let Ok((sock, _)) = server.driver.stack.tcp_accept(listen_sock)
        {
            accepted = Some(sock);
        }
        client.pump.wake_tx();
        server.pump.wake_tx();
        accepted.is_some()
            && client.driver.stack.tcp_state(client_sock) == Some(TcpState::Established)
    });
    assert!(ok, "TCP handshake did not establish within timeout");
    (client_sock, accepted.unwrap())
}

fn transfer_stream(
    tx: &AttachedSandbox,
    tx_sock: TcpSocketId,
    rx: &AttachedSandbox,
    rx_sock: TcpSocketId,
    payload: &[u8],
) -> Vec<u8> {
    let mut sent = 0usize;
    let mut received = Vec::with_capacity(payload.len());
    let mut tmp = vec![0u8; 16 * 1024];

    let ok = wait_until(Duration::from_secs(10), || {
        if sent < payload.len() {
            match tx
                .driver
                .stack
                .tcp_send(tx_sock, &payload[sent..], tx.driver.now_us())
            {
                Ok((n, _)) if n > 0 => {
                    sent += n;
                    tx.pump.wake_tx();
                }
                Ok(_) | Err(Errno::EAGAIN) => {
                    tx.pump.wake_tx();
                }
                Err(e) => panic!("unexpected tcp_send error: {e:?}"),
            }
        }
        loop {
            match rx
                .driver
                .stack
                .tcp_recv(rx_sock, &mut tmp, false, rx.driver.now_us())
            {
                Ok((n, _)) if n > 0 => {
                    received.extend_from_slice(&tmp[..n]);
                    rx.pump.wake_tx();
                }
                Ok(_) | Err(Errno::EAGAIN) => break,
                Err(e) => panic!("unexpected tcp_recv error: {e:?}"),
            }
        }
        sent == payload.len() && received.len() == payload.len()
    });
    assert!(
        ok,
        "stream transfer timed out: sent={sent}/{}, received={}/{}",
        payload.len(),
        received.len(),
        payload.len()
    );
    received
}

fn deterministic_bytes(seed: u8, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut x: u32 = u32::from(seed).wrapping_mul(0x9e37_79b1) ^ 0x1234_5678;
    for _ in 0..len {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        out.push((x >> 24) as u8);
    }
    out
}

fn test_net_config() -> NetConfig {
    NetConfig {
        tenant_id: 42,
        egress_blocks: vec![
            (Ipv4Addr::new(198, 51, 100, 10), 10_000, 1024),
            (Ipv4Addr::new(198, 51, 100, 10), 11_024, 1024),
            (Ipv4Addr::new(198, 51, 100, 10), 12_048, 1024),
        ],
        egress_uplink: rvisor_worker::EgressUplinkMode::None,
        egress_uplink_allow: Vec::new(),
        egress_uplink_deny: Vec::new(),
        ..NetConfig::default()
    }
}

fn send_test_tunnel_datagram(dst: SocketAddr, region_id: u16, tunnel_key: [u8; 32]) {
    let crypto = TunnelCrypto {
        inter_region_key: tunnel_key,
        inter_region_key_id: 0,
        intra_region_key: None,
    };
    let nonce_gen = NonceGenerator::new();
    let hdr = TunnelHeader::unknown_sandbox(
        JobId::new(9, 999),
        42,
        PlacementEpoch(1),
        region_id.wrapping_add(1),
        region_id,
    );
    let datagram =
        encode_tunnel_datagram(hdr, &[], &crypto, &nonce_gen).expect("encode tunnel datagram");
    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind test tunnel sender");
    sender
        .send_to(&datagram, dst)
        .expect("send test tunnel datagram");
}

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

fn sample_envelope(worker_id: u64, job_a: JobId, job_b: JobId) -> HandoverEnvelope {
    HandoverEnvelope {
        worker_id,
        lease_term: LeaseTerm(7),
        highest_leader_term: LeaderTerm(19),
        worker_binary_version: 2026_1130,
        listen_fd_count: 1,
        standby_switch_fd_count: 0, // populated automatically by execute_handover_with_net
        jobs: vec![
            HandoverJobRecord {
                job_id: job_a,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: std::process::id(),
                fd_count: 1,
            },
            HandoverJobRecord {
                job_id: job_b,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: std::process::id(),
                fd_count: 1,
            },
        ],
    }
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

const EDGE_IP: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x7276, 3, 0, 0, 0, 0, 1);
const EDGE_JOB: JobId = JobId::new(1, 99);
const REGION: u16 = 3;
const TEST_KEY: [u8; 32] = [42; 32];
const LOCAL_IP: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);

fn edge_socket() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

fn edge_worker(edges: &[&UdpSocket], policy: EgressPolicy) -> (WorkerNet, WardenNicHandle) {
    let cfg = NetConfig {
        edge_addrs: edges
            .iter()
            .map(|edge| edge.local_addr().unwrap())
            .collect(),
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&cfg, 1, REGION, TEST_KEY).unwrap();
    let (port, nic) = InMemoryNicPort::pair_default();
    net.switch()
        .register_sandbox(SandboxRegistration {
            job_id: EDGE_JOB,
            tenant_id: 42,
            network_id: 42,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![DedicatedIngressIp {
                region_id: REGION,
                ip: LOCAL_IP.into(),
            }],
            egress_policy: policy,
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .unwrap();
    (net, nic)
}

fn edge_crypto(key: [u8; 32]) -> TunnelCrypto {
    TunnelCrypto {
        intra_region_key: Some(intra_region_mac_key(&key)),
        inter_region_key: key,
        inter_region_key_id: 0,
    }
}

fn send_edge_syn(
    edge: &UdpSocket,
    net: &WorkerNet,
    job: JobId,
    dst_region: u16,
    flags: TunnelFlags,
    key: [u8; 32],
) -> Vec<u8> {
    let syn = build_ipv6_tcp_packet(
        EDGE_IP,
        net.sandbox_ipv6(job),
        40000,
        8080,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    let header = TunnelHeader::data(
        job,
        42,
        PlacementEpoch(1),
        net.switch().region_id(),
        dst_region,
        flags,
        syn.len() as u32,
    );
    let wire =
        encode_tunnel_datagram(header, &syn, &edge_crypto(key), &NonceGenerator::new()).unwrap();
    edge.send_to(&wire, net.tunnel_addr()).unwrap();
    syn
}

fn send_and_check_edge_reply(net: &WorkerNet, nic: &WardenNicHandle, edge: &UdpSocket) {
    let reply = build_ipv6_tcp_packet(
        net.sandbox_ipv6(EDGE_JOB),
        EDGE_IP,
        8080,
        40000,
        10,
        2,
        tcp_flags::PSH | tcp_flags::ACK,
        65535,
        b"reply",
    );
    nic.tx_send(NicFrame::new_ip(reply.clone())).unwrap();
    edge.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut buf = [0; 256];
    let (size, source) = edge.recv_from(&mut buf).expect("receive sandbox reply");
    assert_eq!(source, net.tunnel_addr());
    let (header, packet) =
        decode_tunnel_datagram(&buf[..size], REGION, &edge_crypto(TEST_KEY)).unwrap();
    assert!(header.flags.contains(TunnelFlags::AUTHENTICATED));
    assert!(header.flags.contains(TunnelFlags::EDGE_INGRESS));
    assert_eq!(header.job_id, EDGE_JOB);
    assert_eq!(packet, reply);
    assert!(wait_until(Duration::from_secs(5), || {
        net.switch().stats().edge_ingress_reply_forwarded == 1
    }));
}

fn assert_edge_is_quiet(edge: &UdpSocket, unexpected: &str) {
    edge.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    assert!(
        matches!(
            edge.recv(&mut [0; 1]),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
        ),
        "expected 300 ms without {unexpected}"
    );
}

#[test]
fn net_edge_rejects_own_bound_tunnel_address() {
    let edge = edge_socket();
    let mut cfg = NetConfig {
        edge_addrs: vec![edge.local_addr().unwrap()],
        ..NetConfig::default()
    };
    let bound = WorkerNet::bind(&cfg).unwrap();
    let addr = bound.tunnel_addr();
    cfg.edge_addrs.push(addr);
    let err = bound
        .start(&cfg, 1, REGION, TEST_KEY)
        .err()
        .expect("own edge accepted");
    assert!(
        err.to_string()
            .contains(&format!("--net-edge value `{addr}`")),
        "{err}"
    );

    cfg.edge_addrs.pop();
    let bound = WorkerNet::bind(&cfg).unwrap();
    assert_ne!(bound.tunnel_addr().port(), cfg.edge_addrs[0].port());
    bound.start(&cfg, 1, REGION, TEST_KEY).unwrap();
}

#[test]
fn net_edge_rejects_plain_ipv4_address_of_mapped_tunnel() {
    let mut cfg = NetConfig {
        tunnel_bind: "[::ffff:127.0.0.1]:0".parse().unwrap(),
        ..NetConfig::default()
    };
    let bound = WorkerNet::bind(&cfg).expect("bind IPv4-mapped loopback tunnel");
    let edge = (Ipv4Addr::LOCALHOST, bound.tunnel_addr().port()).into();
    cfg.edge_addrs.push(edge);
    let err = bound
        .start(&cfg, 1, REGION, TEST_KEY)
        .err()
        .expect("own edge accepted in plain IPv4 form");
    assert!(
        err.to_string().contains(&format!(
            "--net-edge value `{edge}` matches the serving tunnel address"
        )),
        "{err}"
    );
}

#[test]
fn net_edge_delivers_from_another_host_on_the_tunnel_port() {
    let mut cfg = NetConfig::default();
    let (bound, edge) = (0..8)
        .find_map(|_| {
            let bound = WorkerNet::bind(&cfg).unwrap();
            match UdpSocket::bind(("127.0.0.2", bound.tunnel_addr().port())) {
                Ok(edge) => Some((bound, edge)),
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => None,
                Err(e) => panic!("bind loopback edge: {e}"),
            }
        })
        .expect("no free shared port for worker and edge in eight attempts");
    cfg.edge_addrs.push(edge.local_addr().unwrap());
    let net = bound.start(&cfg, 1, REGION, TEST_KEY).unwrap();
    let tmp = TempDirGuard::new("same-port-edge");
    let sandbox = attach_live_sandbox(
        &net,
        tmp.path(),
        EDGE_JOB,
        PlacementEpoch(1),
        Instant::now() + Duration::from_secs(60),
        None,
    );
    let rx_before = sandbox.pump.stats().rx_frames;
    send_edge_syn(
        &edge,
        &net,
        EDGE_JOB,
        REGION,
        TunnelFlags::EDGE_INGRESS,
        TEST_KEY,
    );
    assert!(wait_until(Duration::from_secs(5), || {
        sandbox.pump.stats().rx_frames == rx_before + 1
    }));
}

#[test]
fn net_edge_rejects_own_inherited_tunnel_address_and_active_keeps_forwarding() {
    let tmp = TempDirGuard::new("own-edge");
    let edge = edge_socket();
    let mut cfg = NetConfig {
        edge_addrs: vec![edge.local_addr().unwrap()],
        ..NetConfig::default()
    };
    let active = WorkerNet::start(&cfg, 1, REGION, TEST_KEY).unwrap();
    let sandbox = attach_live_sandbox(
        &active,
        tmp.path(),
        EDGE_JOB,
        PlacementEpoch(1),
        Instant::now() + Duration::from_secs(60),
        None,
    );

    let addr = active.tunnel_addr();
    cfg.edge_addrs.push(addr);
    let (tx, mut rx) = UnixStream::pair().unwrap();
    active.prepare_live_upgrade(&tx).unwrap();
    let err = StandbyWorkerNet::prepare_from_peer(&cfg, 1, REGION, TEST_KEY, &rx)
        .err()
        .expect("own edge accepted during prepare");
    assert!(
        err.to_string()
            .contains(&format!("--net-edge value `{addr}`")),
        "{err}"
    );
    rx.set_nonblocking(true).unwrap();
    assert_eq!(rx.read(&mut [0]).expect("NIC bundle must remain unread"), 1);

    let rx_before = sandbox.pump.stats().rx_frames;
    send_edge_syn(
        &edge,
        &active,
        EDGE_JOB,
        REGION,
        TunnelFlags::EDGE_INGRESS,
        TEST_KEY,
    );
    assert!(wait_until(Duration::from_secs(5), || {
        active.switch().stats().edge_ingress_delivered == 1
            && sandbox.pump.stats().rx_frames == rx_before + 1
    }));
}

#[test]
fn net_edge_delivers_signed_ingress_and_returns_signed_reply_to_sender() {
    let first = edge_socket();
    let sender = edge_socket();
    let (net, nic) = edge_worker(&[&first, &sender], EgressPolicy::deny_all());
    let syn = send_edge_syn(
        &sender,
        &net,
        EDGE_JOB,
        REGION,
        TunnelFlags::EDGE_INGRESS,
        TEST_KEY,
    );
    let mut frames = Vec::new();
    assert!(wait_until(Duration::from_secs(5), || {
        nic.rx_recv_batch(&mut frames, 1) == 1
    }));
    assert_eq!(net.switch().stats().edge_ingress_delivered, 1);
    assert_eq!(frames[0].payload, syn);
    send_and_check_edge_reply(&net, &nic, &sender);
    assert_eq!(net.switch().stats().edge_ingress_reply_fallback_sends, 0);
}

fn assert_edge_ingress_dropped(
    edges: &[&UdpSocket],
    sender: &UdpSocket,
    dst_region: u16,
    key: [u8; 32],
    drops: fn(&rvisor_worker_switch::SwitchStats) -> u64,
) {
    let (net, nic) = edge_worker(edges, EgressPolicy::deny_all());
    send_edge_syn(
        sender,
        &net,
        EDGE_JOB,
        dst_region,
        TunnelFlags::EDGE_INGRESS,
        key,
    );
    assert_ingress_drop(&net, &nic, drops);
}

fn assert_ingress_drop(
    net: &WorkerNet,
    nic: &WardenNicHandle,
    drops: fn(&rvisor_worker_switch::SwitchStats) -> u64,
) {
    assert!(wait_until(Duration::from_secs(5), || {
        drops(&net.switch().stats()) == 1
    }));
    assert_eq!(net.switch().stats().edge_ingress_delivered, 0);
    assert_eq!(net.switch().edge_ingress_peer_count(), 0);
    assert_eq!(nic.rx_recv_batch(&mut Vec::new(), 1), 0);
}

#[test]
fn net_edge_drops_signed_ingress_from_unlisted_sender() {
    assert_edge_ingress_dropped(&[&edge_socket()], &edge_socket(), REGION, TEST_KEY, |s| {
        s.edge_ingress_unauthenticated_drops
    });
}

#[test]
fn net_edge_drops_ingress_to_another_region_from_listed_sender() {
    let edge = edge_socket();
    assert_edge_ingress_dropped(&[&edge], &edge, REGION + 1, TEST_KEY, |s| {
        s.edge_ingress_invalid_drops
    });
}

#[test]
fn net_edge_drops_aead_ingress_from_listed_sender() {
    let edge = edge_socket();
    let (net, nic) = edge_worker(&[&edge], EgressPolicy::deny_all());
    send_edge_syn(
        &edge,
        &net,
        EDGE_JOB,
        REGION,
        TunnelFlags::EDGE_INGRESS.union(TunnelFlags::ENCRYPTED),
        TEST_KEY,
    );
    assert_ingress_drop(&net, &nic, |s| s.edge_ingress_invalid_drops);
}

#[test]
fn net_edge_drops_bad_mac_from_listed_sender() {
    let edge = edge_socket();
    assert_edge_ingress_dropped(&[&edge], &edge, REGION, [13; 32], |s| s.crypto_auth_drops);
}

#[test]
fn net_edge_drops_signed_ingress_when_no_edges_are_configured() {
    assert_edge_ingress_dropped(&[], &edge_socket(), REGION, TEST_KEY, |s| {
        s.edge_ingress_unauthenticated_drops
    });
}

#[test]
fn net_edge_unlearned_reply_goes_to_first_listed_edge() {
    let first = edge_socket();
    let second = edge_socket();
    let (net, nic) = edge_worker(&[&first, &second], EgressPolicy::deny_all());
    send_and_check_edge_reply(&net, &nic, &first);
    assert_eq!(net.switch().stats().edge_ingress_reply_fallback_sends, 1);
    assert_edge_is_quiet(&first, "a second fallback reply at the first edge");
    assert_edge_is_quiet(&second, "a fallback reply at the second edge");
}

#[test]
fn net_edge_does_not_tunnel_allowed_outbound_traffic_without_an_uplink() {
    let first = edge_socket();
    let second = edge_socket();
    let dst = Ipv4Addr::new(8, 8, 8, 8);
    let (net, nic) = edge_worker(
        &[&first, &second],
        EgressPolicy::allow_cidrs(vec![IpCidr::v4(dst, 32)]),
    );
    let syn = build_ipv4_tcp_packet(LOCAL_IP, dst, 40000, 443, 1, 0, tcp_flags::SYN, 65535, &[]);
    let before = net.switch().stats();
    nic.tx_send(NicFrame::new_ip(syn)).unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        net.switch().stats().egress_forwarded_datagrams == 1
    }));
    assert_eq!(
        net.switch().stats().egress_no_route_drops,
        before.egress_no_route_drops + 1
    );
    assert_edge_is_quiet(&first, "outbound traffic at the first edge");
    assert_edge_is_quiet(&second, "outbound traffic at the second edge");
    assert_eq!(
        net.switch().stats().tunnel_tx_datagrams,
        before.tunnel_tx_datagrams
    );
}
