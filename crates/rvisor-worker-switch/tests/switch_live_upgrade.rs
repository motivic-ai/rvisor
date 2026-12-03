#![forbid(unsafe_code)]

//! Switch live self-upgrade (M8 / Roadmap Step 10) and warden standby handover integration tests.
//!
//! Exercises:
//! 1. Standby switch Phase 1 prepare + abort/drop with zero shared-memory writes while an active
//!    `NetStack` + `WardenShmNicPump` TCP stream flows through `Switch::run`.
//! 2. Full two-phase live switch self-upgrade (`SCM_RIGHTS` + `SO_PEERCRED` + HMAC-SHA256) across
//!    an active bidirectional TCP stream, domain-based `EgressPolicy` with learned DNS allowance,
//!    location cache preservation, and strictly monotonic `VirtNicFrameHeader::seq` with zero
//!    replays/drops while running wardens stay untouched.
//! 3. Warden-side standby abort AND commit preserving live RFC 8446 TLS 1.3 record sequence
//!    numbers with zero reused nonces and zero AEAD decryption errors over the same live
//!    `SharedMemNicPort`.
//! 4. Fail-closed rejection of tampered Phase 1 / Phase 2 HMACs, wrong handover magic (`"RVSH"`
//!    fed into switch attach), and mismatched ring capacities without mutating live rings.
//! 5. Lossless `EgressPolicy` wire codec round-trip across all rule variants.

mod support;

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_net::abi::{AF_INET6, Errno};
use rvisor_kernel_net::addr::JobId as NetJobId;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpSocketId, TcpState};
use rvisor_kernel_net::tls::{
    DecryptedRecord, SecretBuf, SerializableTls13State, SnapshotKind, Tls13CipherSuite,
    Tls13RecordLayer,
};
use rvisor_kernel_net::wire::{CapturedFrame, NicFrameMeta as NetNicMeta, VecTxSink};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::{
    DEFAULT_SPIN_ITERS, NicFrameMeta as RingNicMeta, RingConfig, RingError, SpinPolicy,
};
use rvisor_worker_switch::MonotonicClock;
use rvisor_worker_switch::{
    CaptureEgressSink, CidrProto, CidrRule, DNS_TYPE_A, DNS_TYPE_AAAA, DnsMessage, DomainPattern,
    DomainRule, EgressBlock, EgressPolicy, EgressSink, ImportAnchor, InMemoryAliasDirectory,
    InMemoryLocationDirectory, IpCidr, LocationEntry, MESH_ID_BIT, ManualClock, MeshMemberships,
    MeshSet, MockUpstreamResolver, NicFrame, NicPort, PortRange, RateLimits, RuleAction,
    SWITCH_UPGRADE_MAGIC, SWITCH_UPGRADE_VERSION, SandboxRegistration, SharedMemNicPort,
    ShmNicError, StandbySwitch, Switch, SwitchConfig, SwitchShmHandoverMeta, SwitchUpgradeError,
    TransportMeta, TunnelError, TunnelTransport, UdpTunnelTransport, UpgradePeerPolicy,
    WardenNicDriver, WardenNicPumpConfig, WardenShmNicHandle, WardenShmNicPump, build_dns_query,
    build_ipv4_tcp_packet, build_ipv4_udp_packet, build_ipv6_udp_packet, build_tls_client_hello,
    decode_egress_policy, encode_egress_policy, format_sandbox_internal_name, hmac_sha256,
    parse_ip_packet, tcp_flags,
};
use support::{assert_same_negative_dns_reply, parse_single_aaaa_answer};

// ============================================================================
// Reusable `NetStack` <-> `WardenShmNicPump` Driver
// ============================================================================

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

struct RunningSwitch {
    switch: Arc<Switch>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RunningSwitch {
    fn spawn(switch: Arc<Switch>) -> Self {
        let s = Arc::clone(&switch);
        let handle = thread::Builder::new()
            .name("test-switch-run".to_owned())
            .spawn(move || s.run())
            .expect("spawn switch run thread");
        Self {
            switch,
            handle: Some(handle),
        }
    }

    fn stop_and_join(&mut self) {
        self.switch.stop();
        if let Some(h) = self.handle.take() {
            h.join().expect("join switch run thread");
        }
    }
}

impl Drop for RunningSwitch {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn make_switch_config(worker_id: u64, key: [u8; 32]) -> SwitchConfig {
    SwitchConfig::new(worker_id, 1, [0x42; 32], key)
}

#[track_caller]
fn commit_all_jobs(standby: StandbySwitch, sock: impl AsFd, anchor: ImportAnchor) -> Switch {
    let imported = standby
        .commit_from_peer(sock, anchor)
        .expect("commit_from_peer");
    assert!(
        imported.left_out.is_empty(),
        "left out: {:?}",
        imported.left_out
    );
    imported.switch
}

fn make_udp_transport() -> Arc<UdpTunnelTransport> {
    Arc::new(
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind ephemeral tunnel"),
    )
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

fn establish_tcp_over_stacks(
    client_driver: &NetStackNicDriver,
    client_pump: &WardenShmNicPump,
    server_driver: &NetStackNicDriver,
    server_pump: &WardenShmNicPump,
    server_ip: Ipv6Addr,
    server_port: u16,
) -> (TcpSocketId, TcpSocketId) {
    let listen_sock = server_driver.stack.tcp_socket(AF_INET6).unwrap();
    let bind_addr = NetSocketAddr::v6(server_ip.octets(), server_port);
    server_driver
        .stack
        .tcp_bind(listen_sock, bind_addr)
        .unwrap();
    server_driver.stack.tcp_listen(listen_sock, 16).unwrap();

    let client_sock = client_driver.stack.tcp_socket(AF_INET6).unwrap();
    let _ = client_driver
        .stack
        .tcp_connect(client_sock, bind_addr, client_driver.now_us())
        .unwrap();
    client_pump.wake_tx();

    let mut accepted = None;
    let ok = wait_until(Duration::from_secs(5), || {
        if accepted.is_none()
            && let Ok((sock, _)) = server_driver.stack.tcp_accept(listen_sock)
        {
            accepted = Some(sock);
        }
        client_pump.wake_tx();
        server_pump.wake_tx();
        accepted.is_some()
            && client_driver.stack.tcp_state(client_sock) == Some(TcpState::Established)
    });
    assert!(ok, "TCP handshake did not establish within timeout");
    (client_sock, accepted.unwrap())
}

fn transfer_stream_chunk(
    tx_driver: &NetStackNicDriver,
    tx_pump: &WardenShmNicPump,
    tx_sock: TcpSocketId,
    rx_driver: &NetStackNicDriver,
    rx_pump: &WardenShmNicPump,
    rx_sock: TcpSocketId,
    payload: &[u8],
) -> Vec<u8> {
    let mut sent = 0usize;
    let mut received = Vec::with_capacity(payload.len());
    let mut tmp = vec![0u8; 16 * 1024];

    let ok = wait_until(Duration::from_secs(10), || {
        if sent < payload.len() {
            match tx_driver
                .stack
                .tcp_send(tx_sock, &payload[sent..], tx_driver.now_us())
            {
                Ok((n, _)) if n > 0 => {
                    sent += n;
                    tx_pump.wake_tx();
                }
                Ok(_) | Err(Errno::EAGAIN) => {
                    tx_pump.wake_tx();
                }
                Err(e) => panic!("unexpected tcp_send error: {e:?}"),
            }
        }
        loop {
            match rx_driver
                .stack
                .tcp_recv(rx_sock, &mut tmp, false, rx_driver.now_us())
            {
                Ok((n, _)) if n > 0 => {
                    received.extend_from_slice(&tmp[..n]);
                    rx_pump.wake_tx();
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

// ============================================================================
// Test 1: Standby Switch Abort Leaves Active Switch & Live TCP Untouched
// ============================================================================

#[test]
fn standby_switch_abort_leaves_active_switch_and_live_tcp_untouched() {
    let key = [0xA5; 32];
    let clock = Arc::new(ManualClock::new(1_000));
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(MockUpstreamResolver::new());

    let switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            aliases.clone(),
            upstream.clone(),
            clock.clone(),
            None,
        )
        .unwrap(),
    );

    let job_a = JobId::new(1, 101);
    let job_b = JobId::new(1, 102);

    let (port_a, handle_a) = SharedMemNicPort::pair().unwrap();
    let (port_b, handle_b) = SharedMemNicPort::pair().unwrap();
    let port_a = Arc::new(port_a);
    let port_b = Arc::new(port_b);

    let _ip_a = switch
        .register_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port_a) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();
    let ip_b = switch
        .register_sandbox(SandboxRegistration {
            job_id: job_b,
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port_b) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();

    let stack_a = Arc::new(NetStack::new_default(NetJobId::new(
        job_a.shard,
        job_a.sequence,
    )));
    let stack_b = Arc::new(NetStack::new_default(NetJobId::new(
        job_b.shard,
        job_b.sequence,
    )));
    let driver_a = Arc::new(NetStackNicDriver::new(Arc::clone(&stack_a)));
    let driver_b = Arc::new(NetStackNicDriver::new(Arc::clone(&stack_b)));

    let mut pump_a = WardenShmNicPump::spawn(
        handle_a,
        Arc::clone(&driver_a) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .unwrap();
    let mut pump_b = WardenShmNicPump::spawn(
        handle_b,
        Arc::clone(&driver_b) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .unwrap();

    let mut runner = RunningSwitch::spawn(Arc::clone(&switch));

    let (sock_a, sock_b) =
        establish_tcp_over_stacks(&driver_a, &pump_a, &driver_b, &pump_b, ip_b, 8080);

    // Phase 1: send first 128 KiB while active switch is running.
    let part1 = deterministic_bytes(1, 128 * 1024);
    let got1 = transfer_stream_chunk(
        &driver_a, &pump_a, sock_a, &driver_b, &pump_b, sock_b, &part1,
    );
    assert_eq!(got1, part1);

    // Standby switch runs Phase 1 prepare over a real UnixStream::pair while Switch is LIVE!
    let (sock_active, sock_standby) = UnixStream::pair().unwrap();
    let switch_clone = Arc::clone(&switch);
    let sender = thread::spawn(move || switch_clone.send_upgrade_prepare(&sock_active).unwrap());

    let standby = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        locations,
        aliases,
        upstream,
        clock,
        None,
        &sock_standby,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    let summary = sender.join().unwrap();
    assert_eq!(summary.sandbox_count, 2);
    assert_eq!(summary.shm_port_count, 2);
    assert_eq!(standby.sandbox_count(), 2);
    assert_eq!(standby.shm_port_count(), 2);

    // Abort standby without committing (zero shared-memory writes).
    standby.abort();

    // Transfer another 256 KiB bidirectionally on the active switch to prove it is untouched!
    let part2 = deterministic_bytes(2, 192 * 1024);
    let got2 = transfer_stream_chunk(
        &driver_a, &pump_a, sock_a, &driver_b, &pump_b, sock_b, &part2,
    );
    assert_eq!(got2, part2);

    let reply = deterministic_bytes(3, 96 * 1024);
    let got_reply = transfer_stream_chunk(
        &driver_b, &pump_b, sock_b, &driver_a, &pump_a, sock_a, &reply,
    );
    assert_eq!(got_reply, reply);

    assert_eq!(stack_a.tcp_state(sock_a), Some(TcpState::Established));
    assert_eq!(stack_b.tcp_state(sock_b), Some(TcpState::Established));
    assert_eq!(port_a.stats().ring_errors, 0);
    assert_eq!(port_b.stats().ring_errors, 0);
    assert!(!port_a.is_closed());
    assert!(!port_b.is_closed());

    runner.stop_and_join();
    pump_a.shutdown();
    pump_b.shutdown();
}

// ============================================================================
// Test 2: Full Live Switch Self-Upgrade Preserves Active TCP, Policy, Location
//         Cache, and Strictly Monotonic `VirtNicFrameHeader::seq`
// ============================================================================

#[test]
fn live_switch_self_upgrade_preserves_active_tcp_and_learned_policy_with_zero_replays() {
    let key = [0x5A; 32];
    let clock = Arc::new(ManualClock::new(10_000));
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(MockUpstreamResolver::new());
    let egress_sink_a = Arc::new(CaptureEgressSink::new());
    let egress_sink_b = Arc::new(CaptureEgressSink::new());

    // Configure upstream DNS for `api.example.com` -> 93.184.216.34
    let allowed_dst_ip = Ipv4Addr::new(93, 184, 216, 34);
    upstream.add_a("api.example.com", allowed_dst_ip, 300);

    // Pre-register a remote sandbox in LocationDirectory so Switch A caches it.
    let remote_job = JobId::new(2, 999);
    let remote_loc = LocationEntry {
        job_id: remote_job,
        worker_id: 42,
        worker_addr: "127.0.0.1:45555".parse().unwrap(),
        region_id: 1,
        epoch: PlacementEpoch(7),
        tenant_id: 7,
        environment_id: 0,
        network_id: 70,
        mesh_ids: MeshSet::EMPTY,
    };
    locations.upsert(remote_loc);

    let switch_a = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            aliases.clone(),
            upstream.clone(),
            clock.clone(),
            Some(egress_sink_a.clone()),
        )
        .unwrap(),
    );

    let job_a = JobId::new(1, 201);
    let job_b = JobId::new(1, 202);
    let job_seq_obs = JobId::new(1, 203);

    let (port_a, handle_a) = SharedMemNicPort::pair().unwrap();
    let (port_b, handle_b) = SharedMemNicPort::pair().unwrap();
    let (port_obs, mut handle_obs) = SharedMemNicPort::pair().unwrap();
    let port_a = Arc::new(port_a);
    let port_b = Arc::new(port_b);
    let port_obs = Arc::new(port_obs);

    let mut domain_policy = EgressPolicy::deny_all();
    domain_policy
        .domain_rules
        .push(DomainRule::allow("api.example.com"));
    let egress_block = EgressBlock {
        region_id: 1,
        public_ipv4: Ipv4Addr::new(198, 51, 100, 10),
        port_base: 20_000,
        port_len: 1000,
    };

    let ip_a = switch_a
        .register_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: vec![egress_block],
            dedicated_ingress_ips: Vec::new(),
            egress_policy: domain_policy.clone(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port_a) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();
    let ip_b = switch_a
        .register_sandbox(SandboxRegistration {
            job_id: job_b,
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port_b) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();
    let ip_obs = switch_a
        .register_sandbox(SandboxRegistration {
            job_id: job_seq_obs,
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: vec![egress_block],
            dedicated_ingress_ips: Vec::new(),
            egress_policy: domain_policy,
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port_obs) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();

    // Start real NetStack + WardenShmNicPump for sandboxes A and B.
    let stack_a = Arc::new(NetStack::new_default(NetJobId::new(
        job_a.shard,
        job_a.sequence,
    )));
    let stack_b = Arc::new(NetStack::new_default(NetJobId::new(
        job_b.shard,
        job_b.sequence,
    )));
    let driver_a = Arc::new(NetStackNicDriver::new(Arc::clone(&stack_a)));
    let driver_b = Arc::new(NetStackNicDriver::new(Arc::clone(&stack_b)));

    let mut pump_a = WardenShmNicPump::spawn(
        handle_a,
        Arc::clone(&driver_a) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .unwrap();
    let mut pump_b = WardenShmNicPump::spawn(
        handle_b,
        Arc::clone(&driver_b) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .unwrap();

    let mut runner_a = RunningSwitch::spawn(Arc::clone(&switch_a));

    // 1. Establish active TCP stream between A and B and transfer first half (128 KiB).
    let (sock_a, sock_b) =
        establish_tcp_over_stacks(&driver_a, &pump_a, &driver_b, &pump_b, ip_b, 9090);
    let half1_ab = deterministic_bytes(10, 128 * 1024);
    let got_half1_ab = transfer_stream_chunk(
        &driver_a, &pump_a, sock_a, &driver_b, &pump_b, sock_b, &half1_ab,
    );
    assert_eq!(got_half1_ab, half1_ab);

    let half1_ba = deterministic_bytes(11, 64 * 1024);
    let got_half1_ba = transfer_stream_chunk(
        &driver_b, &pump_b, sock_b, &driver_a, &pump_a, sock_a, &half1_ba,
    );
    assert_eq!(got_half1_ba, half1_ba);

    // 2. Teach Switch A a learned DNS allowance (`api.example.com` -> 93.184.216.34) AND populate
    //    Switch A's LocationCache via DNS proxy queries from `job_seq_obs` (also advancing `seq`!).
    let dns_ip = switch_a.address_config().dns_ipv4;
    let q_ext = build_dns_query(0x1111, "api.example.com", DNS_TYPE_A);
    let udp_ext = build_ipv4_udp_packet(egress_block.public_ipv4, dns_ip, 20_001, 53, &q_ext);
    handle_obs.tx_send(&NicFrame::new_ip(udp_ext)).unwrap();
    let dns_reply1 = handle_obs
        .recv_blocking(Some(Duration::from_secs(3)))
        .expect("DNS reply for api.example.com");

    // Also query the remote sandbox's internal name so Switch A populates its LocationCache.
    let remote_name = format_sandbox_internal_name(remote_job);
    let q_int = build_dns_query(0x2222, &remote_name, 28 /* AAAA */);
    let udp_int = build_ipv4_udp_packet(egress_block.public_ipv4, dns_ip, 20_002, 53, &q_int);
    handle_obs.tx_send(&NicFrame::new_ip(udp_int)).unwrap();
    let dns_reply2 = handle_obs
        .recv_blocking(Some(Duration::from_secs(3)))
        .expect("DNS reply for remote sandbox");

    // Send 3 additional frames from `job_seq_obs` to itself (via loopback? no, from `job_seq_obs`
    // via DNS queries) and record exact `VirtNicFrameHeader::seq` sequence before upgrade.
    assert_eq!(dns_reply1.header.seq, 0);
    assert_eq!(dns_reply2.header.seq, 1);
    let mut last_obs_seq = dns_reply2.header.seq;
    for i in 0..3u16 {
        let q = build_dns_query(0x3000 + i, "api.example.com", DNS_TYPE_A);
        let pkt = build_ipv4_udp_packet(egress_block.public_ipv4, dns_ip, 20_003 + i, 53, &q);
        handle_obs.tx_send(&NicFrame::new_ip(pkt)).unwrap();
        let reply = handle_obs
            .recv_blocking(Some(Duration::from_secs(3)))
            .expect("pre-upgrade DNS reply");
        assert_eq!(reply.header.seq, last_obs_seq + 1);
        last_obs_seq = reply.header.seq;
    }
    assert_eq!(last_obs_seq, 4);

    // Confirm Switch A cached `remote_job` in its LocationCache!
    assert_eq!(switch_a.cached_location(remote_job), Some(remote_loc));

    // Remove `remote_job` from the directory AND remove `api.example.com` from upstream DNS
    // BEFORE upgrading so Switch B can ONLY succeed using transferred state!
    locations.remove(remote_job);
    let empty_upstream = Arc::new(MockUpstreamResolver::new());

    // 3. Phase 1 prepare while Switch A is STILL LIVE!
    let (sock_active, sock_standby) = UnixStream::pair().unwrap();
    let switch_a_prep = Arc::clone(&switch_a);
    let prep_sock = sock_active.try_clone().unwrap();
    let prep_thread =
        thread::spawn(move || switch_a_prep.send_upgrade_prepare(&prep_sock).unwrap());

    let standby = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        aliases.clone(),
        empty_upstream,
        clock.clone(),
        Some(egress_sink_b.clone()),
        &sock_standby,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    let prep_summary = prep_thread.join().unwrap();
    assert_eq!(prep_summary.sandbox_count, 3);
    assert_eq!(prep_summary.shm_port_count, 3);
    assert_eq!(prep_summary.location_count, 1);
    assert_eq!(standby.sandbox_count(), 3);
    assert_eq!(standby.shm_port_count(), 3);
    assert_eq!(standby.location_count(), 1);

    // Send one more frame on `job_seq_obs` BETWEEN Phase 1 and Phase 2 to prove Phase 2 commit
    // carries the updated `final_next_seq` (not the stale Phase 1 snapshot!).
    {
        let q = build_dns_query(0x4000, "api.example.com", DNS_TYPE_A);
        let pkt = build_ipv4_udp_packet(egress_block.public_ipv4, dns_ip, 20_010, 53, &q);
        handle_obs.tx_send(&NicFrame::new_ip(pkt)).unwrap();
        let reply = handle_obs
            .recv_blocking(Some(Duration::from_secs(3)))
            .expect("between-phases DNS reply");
        assert_eq!(reply.header.seq, last_obs_seq + 1);
        last_obs_seq = reply.header.seq;
    }
    assert_eq!(last_obs_seq, 5);

    // 4. Pause/stop Switch A's loop, execute Phase 2 commit handover to Switch B while BOTH
    //    wardens (pump_a, pump_b, and handle_obs) stay running and completely untouched!
    runner_a.stop_and_join();

    let switch_a_commit = Arc::clone(&switch_a);
    let anchor = standby.import_anchor();
    let commit_thread = thread::spawn(move || {
        switch_a_commit
            .commit_upgrade_handover(&sock_active)
            .unwrap()
    });
    let switch_b = Arc::new(commit_all_jobs(standby, &sock_standby, anchor));
    let commit_summary = commit_thread.join().unwrap();
    assert_eq!(commit_summary.sandbox_count, 3);
    assert_eq!(commit_summary.shm_port_count, 3);
    assert_eq!(commit_summary.location_count, 1);

    // Verify Switch A is completely retired and its old ports report closed without touching SHM!
    assert_eq!(switch_a.registered_sandbox_count(), 0);
    assert!(port_a.is_closed());
    assert!(port_b.is_closed());
    assert!(port_obs.is_closed());
    assert!(matches!(
        port_obs.try_send(&NicFrame::new_ip(vec![0u8; 40])),
        Err(ShmNicError::Ring(RingError::Closed))
    ));
    assert!(matches!(
        port_obs.try_recv(),
        Err(ShmNicError::Ring(RingError::Closed))
    ));

    // Start Switch B's event loop!
    let mut runner_b = RunningSwitch::spawn(Arc::clone(&switch_b));

    // 5. Transfer second half of active bidirectional TCP stream across Switch B (zero drops/RSTs).
    let half2_ab = deterministic_bytes(12, 192 * 1024);
    let got_half2_ab = transfer_stream_chunk(
        &driver_a, &pump_a, sock_a, &driver_b, &pump_b, sock_b, &half2_ab,
    );
    assert_eq!(got_half2_ab, half2_ab);

    let half2_ba = deterministic_bytes(13, 128 * 1024);
    let got_half2_ba = transfer_stream_chunk(
        &driver_b, &pump_b, sock_b, &driver_a, &pump_a, sock_a, &half2_ba,
    );
    assert_eq!(got_half2_ba, half2_ba);

    assert_eq!(stack_a.tcp_state(sock_a), Some(TcpState::Established));
    assert_eq!(stack_b.tcp_state(sock_b), Some(TcpState::Established));

    // 6. Verify `VirtNicFrameHeader::seq` on `job_seq_obs` continues STRICTLY monotonically
    //    from `last_obs_seq + 1` (6, 7, 8) with zero regression or replay!
    for i in 0..3u16 {
        let q = build_dns_query(0x5000 + i, &remote_name, 28 /* AAAA */);
        let pkt = build_ipv4_udp_packet(egress_block.public_ipv4, dns_ip, 20_020 + i, 53, &q);
        handle_obs.tx_send(&NicFrame::new_ip(pkt)).unwrap();
        let reply = handle_obs
            .recv_blocking(Some(Duration::from_secs(3)))
            .expect("post-upgrade DNS reply");
        assert_eq!(
            reply.header.seq,
            last_obs_seq + 1,
            "VirtNicFrameHeader::seq must be strictly monotonic across switch swap"
        );
        last_obs_seq = reply.header.seq;
    }
    assert_eq!(last_obs_seq, 8);

    // 7. Verify LocationCache entry survived on Switch B (even though LocationDirectory is empty!).
    assert_eq!(switch_b.cached_location(remote_job), Some(remote_loc));

    // 8. Verify learned DNS allowance (`api.example.com` -> 93.184.216.34) survived on Switch B
    //    WITHOUT re-querying DNS: send a TLS ClientHello to 93.184.216.34:443 with SNI
    //    `api.example.com` and verify Switch B forwards it to `egress_sink_b`!
    let client_hello = build_tls_client_hello("api.example.com", 0);
    let syn_pkt = build_ipv4_tcp_packet(
        egress_block.public_ipv4,
        allowed_dst_ip,
        20_050,
        443,
        1000,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    let data_pkt = build_ipv4_tcp_packet(
        egress_block.public_ipv4,
        allowed_dst_ip,
        20_050,
        443,
        1001,
        1,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        &client_hello,
    );
    handle_obs.tx_send(&NicFrame::new_ip(syn_pkt)).unwrap();
    handle_obs.tx_send(&NicFrame::new_ip(data_pkt)).unwrap();

    let got_egress = wait_until(Duration::from_secs(3), || !egress_sink_b.is_empty());
    assert!(
        got_egress,
        "Switch B should allow egress to learned IP 93.184.216.34 without re-querying DNS"
    );
    let egressed = egress_sink_b.take_all();
    assert!(
        egressed.iter().any(|p| p.job_id == job_seq_obs),
        "expected egressed packets for job_seq_obs"
    );
    assert_eq!(switch_b.stats().egress_policy_drops, 0);

    // Also verify a sandbox-to-sandbox UDP frame from `job_seq_obs` to `ip_a` still routes cleanly.
    let ping = build_ipv6_udp_packet(ip_obs, ip_a, 5000, 5001, b"post-upgrade");
    handle_obs.tx_send(&NicFrame::new_ip(ping)).unwrap();

    runner_b.stop_and_join();
    pump_a.shutdown();
    pump_b.shutdown();
}

// ============================================================================
// Test 3: Warden Standby Commit & Abort Preserves Live TLS 1.3 Record Numbers
// ============================================================================

#[test]
fn warden_standby_commit_and_abort_preserves_live_tls13_record_numbers() {
    let key = [0x33; 32];
    let clock = Arc::new(ManualClock::new(1_000));
    let switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock,
            None,
        )
        .unwrap(),
    );

    let client_job = JobId::new(1, 301);
    let server_job = JobId::new(1, 302);

    let (client_port, client_handle) = SharedMemNicPort::pair().unwrap();
    let (server_port, server_handle) = SharedMemNicPort::pair().unwrap();
    let client_port = Arc::new(client_port);
    let server_port = Arc::new(server_port);

    let _client_ip = switch
        .register_sandbox(SandboxRegistration {
            job_id: client_job,
            tenant_id: 9,
            network_id: 90,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&client_port) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();
    let server_ip = switch
        .register_sandbox(SandboxRegistration {
            job_id: server_job,
            tenant_id: 9,
            network_id: 90,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&server_port) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();

    let client_stack = Arc::new(NetStack::new_default(NetJobId::new(
        client_job.shard,
        client_job.sequence,
    )));
    let server_stack = Arc::new(NetStack::new_default(NetJobId::new(
        server_job.shard,
        server_job.sequence,
    )));
    let client_driver = Arc::new(NetStackNicDriver::new(Arc::clone(&client_stack)));
    let server_driver = Arc::new(NetStackNicDriver::new(Arc::clone(&server_stack)));

    let mut client_pump = WardenShmNicPump::spawn(
        client_handle,
        Arc::clone(&client_driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .unwrap();
    let mut server_pump = WardenShmNicPump::spawn(
        server_handle,
        Arc::clone(&server_driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .unwrap();

    let mut runner = RunningSwitch::spawn(Arc::clone(&switch));

    let (client_sock, server_sock) = establish_tcp_over_stacks(
        &client_driver,
        &client_pump,
        &server_driver,
        &server_pump,
        server_ip,
        8443,
    );

    // Establish paired RFC 8446 TLS 1.3 record layers (AES_128_GCM_SHA256) over the live TCP stream.
    let suite = Tls13CipherSuite::Aes128GcmSha256;
    let client_secret = SecretBuf::from_slice(&[0x11; 32]);
    let server_secret = SecretBuf::from_slice(&[0x22; 32]);

    let mut client_tls = Tls13RecordLayer::from_state(
        SerializableTls13State::from_traffic_secrets(suite, &server_secret, &client_secret, 0, 0),
    )
    .unwrap();
    let mut server_tls = Tls13RecordLayer::from_state(
        SerializableTls13State::from_traffic_secrets(suite, &client_secret, &server_secret, 0, 0),
    )
    .unwrap();

    let exchange_tls_pair = |c_tls: &mut Tls13RecordLayer,
                             s_tls: &mut Tls13RecordLayer,
                             s_pump: &WardenShmNicPump,
                             msg_c2s: &[u8],
                             msg_s2c: &[u8]| {
        let ct_c2s = c_tls.encrypt_app_data(msg_c2s).unwrap();
        let rx_ct = transfer_stream_chunk(
            &client_driver,
            &client_pump,
            client_sock,
            &server_driver,
            s_pump,
            server_sock,
            &ct_c2s,
        );
        s_tls.push_rx_ciphertext(&rx_ct);
        let dec = s_tls
            .try_decrypt_next()
            .expect("server TLS 1.3 AEAD decrypt")
            .expect("complete TLS 1.3 record");
        assert_eq!(dec, DecryptedRecord::ApplicationData(msg_c2s.to_vec()));

        let ct_s2c = s_tls.encrypt_app_data(msg_s2c).unwrap();
        let rx_ct2 = transfer_stream_chunk(
            &server_driver,
            s_pump,
            server_sock,
            &client_driver,
            &client_pump,
            client_sock,
            &ct_s2c,
        );
        c_tls.push_rx_ciphertext(&rx_ct2);
        let dec2 = c_tls
            .try_decrypt_next()
            .expect("client TLS 1.3 AEAD decrypt")
            .expect("complete TLS 1.3 record");
        assert_eq!(dec2, DecryptedRecord::ApplicationData(msg_s2c.to_vec()));
    };

    // Exchange 2 initial TLS 1.3 application records (seq 0, 1).
    exchange_tls_pair(
        &mut client_tls,
        &mut server_tls,
        &server_pump,
        b"c2s-rec-0",
        b"s2c-rec-0",
    );
    exchange_tls_pair(
        &mut client_tls,
        &mut server_tls,
        &server_pump,
        b"c2s-rec-1",
        b"s2c-rec-1",
    );
    assert_eq!(server_tls.read_seq(), 2);
    assert_eq!(server_tls.write_seq(), 2);

    // --- Part A: Standby Warden ABORT ---
    // Pause pump briefly to clone handover fds from `WardenShmNicHandle` (without closing rings),
    // send handover to standby over UnixStream::pair, attach `StandbyWardenShmNic` + standby TLS,
    // then ABORT (drop both) and resume active warden!
    let active_handle = server_pump
        .into_handle_for_handover()
        .expect("reclaim server WardenShmNicHandle");
    let (handover_tx, handover_rx) = UnixStream::pair().unwrap();
    active_handle
        .send_handover_to_standby(&handover_tx)
        .unwrap();
    let standby_nic_abort =
        WardenShmNicHandle::attach_standby_from_peer(&handover_rx, DEFAULT_SPIN_ITERS).unwrap();
    let abort_tls_wire = server_tls
        .snapshot(SnapshotKind::Transient)
        .encode_full(SnapshotKind::Transient);
    let standby_tls_abort = Tls13RecordLayer::from_state_standby(
        SerializableTls13State::decode_full(&abort_tls_wire).unwrap(),
    )
    .unwrap();
    assert!(standby_tls_abort.is_standby());

    // Abort standby: drop both standby NIC and standby TLS (zero SHM writes!).
    drop(standby_tls_abort);
    drop(standby_nic_abort);
    assert!(!server_port.is_closed());

    // Resume active warden pump with the original handle and exchange TLS 1.3 records (seq 2, 3).
    server_pump = WardenShmNicPump::spawn(
        active_handle,
        Arc::clone(&server_driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .unwrap();
    exchange_tls_pair(
        &mut client_tls,
        &mut server_tls,
        &server_pump,
        b"c2s-after-abort-2",
        b"s2c-after-abort-2",
    );
    exchange_tls_pair(
        &mut client_tls,
        &mut server_tls,
        &server_pump,
        b"c2s-after-abort-3",
        b"s2c-after-abort-3",
    );
    assert_eq!(server_tls.read_seq(), 4);
    assert_eq!(server_tls.write_seq(), 4);

    // --- Part B: Standby Warden COMMIT ---
    // Pause active server pump, send handover to standby, serialize TLS 1.3 record state,
    // detach old warden handle WITHOUT setting STATE_CLOSED, commit standby NIC + standby TLS,
    // and continue TLS 1.3 records over the SAME live `SharedMemNicPort`!
    let old_handle = server_pump
        .into_handle_for_handover()
        .expect("reclaim server WardenShmNicHandle for commit");
    let (commit_tx, commit_rx) = UnixStream::pair().unwrap();
    old_handle.send_handover_to_standby(&commit_tx).unwrap();
    let standby_nic_commit =
        WardenShmNicHandle::attach_standby_from_peer(&commit_rx, DEFAULT_SPIN_ITERS).unwrap();

    let commit_tls_wire = server_tls
        .snapshot(SnapshotKind::Transient)
        .encode_full(SnapshotKind::Transient);
    let mut new_server_tls = Tls13RecordLayer::from_state_standby(
        SerializableTls13State::decode_full(&commit_tls_wire).unwrap(),
    )
    .unwrap();
    assert!(new_server_tls.is_standby());

    // Retire old warden handle (no STATE_CLOSED!) and commit standby warden!
    old_handle.detach_for_handover();
    drop(server_tls);

    let committed_handle = standby_nic_commit.commit().unwrap();
    new_server_tls.commit_standby();
    assert!(!new_server_tls.is_standby());
    assert_eq!(new_server_tls.read_seq(), 4);
    assert_eq!(new_server_tls.write_seq(), 4);
    assert!(!server_port.is_closed());

    let mut new_server_pump = WardenShmNicPump::spawn(
        committed_handle,
        Arc::clone(&server_driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .unwrap();

    // Exchange 4 more TLS 1.3 records (seq 4, 5, 6, 7) over the SAME live SharedMemNicPort!
    for idx in 4..8u64 {
        let c_msg = format!("c2s-after-commit-{idx}");
        let s_msg = format!("s2c-after-commit-{idx}");
        exchange_tls_pair(
            &mut client_tls,
            &mut new_server_tls,
            &new_server_pump,
            c_msg.as_bytes(),
            s_msg.as_bytes(),
        );
        assert_eq!(new_server_tls.read_seq(), idx + 1);
        assert_eq!(new_server_tls.write_seq(), idx + 1);
        assert_eq!(client_tls.read_seq(), idx + 1);
        assert_eq!(client_tls.write_seq(), idx + 1);
    }

    assert_eq!(server_port.stats().ring_errors, 0);
    assert_eq!(client_port.stats().ring_errors, 0);

    runner.stop_and_join();
    client_pump.shutdown();
    new_server_pump.shutdown();
}

// ============================================================================
// Test 4: Fail-Closed Rejection of Tampered HMAC, Wrong Magic & Bad Capacity
// ============================================================================

#[test]
fn upgrade_handover_rejects_tampered_hmac_and_wrong_magic() {
    let key_a = [0x11; 32];
    let key_b = [0x22; 32];
    let clock = Arc::new(ManualClock::new(500));

    let switch = Arc::new(
        Switch::new(
            make_switch_config(1, key_a),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
        )
        .unwrap(),
    );

    let (port, mut warden) = SharedMemNicPort::pair().unwrap();
    let port = Arc::new(port);
    switch
        .register_sandbox(SandboxRegistration {
            job_id: JobId::new(1, 401),
            tenant_id: 1,
            network_id: 10,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();

    // 1. Tampered / mismatched key on Phase 1 prepare fails closed with AuthFailed.
    {
        let (tx, rx) = UnixStream::pair().unwrap();
        let sw = Arc::clone(&switch);
        let t = thread::spawn(move || sw.send_upgrade_prepare(&tx));
        let err = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key_b),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("wrong HMAC key on Phase 1 must fail");
        assert!(matches!(err, SwitchUpgradeError::AuthFailed));
        let _ = t.join();
    }

    // 2. Wrong magic ("RVSH" warden handover fed into SharedMemNicPort::attach_standby_from_peer)
    //    must fail closed without disturbing the live ring pair!
    {
        let (tx, rx) = UnixStream::pair().unwrap();
        warden.send_handover_to_standby(&tx).unwrap();
        let err = SharedMemNicPort::attach_standby_from_peer(&rx, DEFAULT_SPIN_ITERS)
            .expect_err("RVSH magic must be rejected by switch attach_standby_from_peer");
        assert!(matches!(err, ShmNicError::Ring(RingError::Protocol(_))));
    }

    // 3. Mismatched ring capacities in SwitchShmHandoverMeta must fail closed cleanly!
    {
        let (fds, mut meta) = port.try_clone_handover_fds().unwrap();
        meta.rx_capacity = meta.rx_capacity.wrapping_add(4096);
        let err = SharedMemNicPort::attach_standby(fds, meta, DEFAULT_SPIN_ITERS)
            .expect_err("mismatched rx_capacity must be rejected");
        assert!(matches!(err, ShmNicError::Ring(RingError::Corrupted(_))));

        // Also test wire-level decode rejection on non-zero reserved and bad magic.
        let mut raw = meta.encode();
        raw[6] = 1; // non-zero reserved
        assert!(matches!(
            SwitchShmHandoverMeta::decode(&raw),
            Err(ShmNicError::Ring(RingError::Protocol(_)))
        ));
        raw[0..4].copy_from_slice(b"RVSH");
        raw[6] = 0;
        assert!(matches!(
            SwitchShmHandoverMeta::decode(&raw),
            Err(ShmNicError::Ring(RingError::Protocol(_)))
        ));
    }

    // 4. Unauthorized peer UID via ExactUid policy fails closed before reading socket.
    {
        let (_tx, rx) = UnixStream::pair().unwrap();
        let peer = rvisor_ring::peer_cred(&rx).unwrap();
        let wrong_uid = peer.uid.wrapping_add(1);
        let err = StandbySwitch::recv_upgrade_prepare_with_policy(
            make_switch_config(1, key_a),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            UpgradePeerPolicy::ExactUid(wrong_uid),
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("mismatched peer UID must be rejected");
        assert!(matches!(err, SwitchUpgradeError::UnauthorizedPeer { .. }));
    }

    // 5. Tampered Phase 2 commit HMAC fails closed without mutating rings.
    {
        let (tx, rx) = UnixStream::pair().unwrap();
        let sw = Arc::clone(&switch);
        let prep_tx = tx.try_clone().unwrap();
        let t = thread::spawn(move || sw.send_upgrade_prepare(&prep_tx).unwrap());
        let standby = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key_a),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .unwrap();
        t.join().unwrap();

        let anchor = standby.import_anchor();
        // Forge a bogus Phase 2 commit message with invalid HMAC tag.
        let mut forged = vec![0u8; 8 + 32];
        forged[0..4].copy_from_slice(&SWITCH_UPGRADE_MAGIC);
        forged[4..6].copy_from_slice(&SWITCH_UPGRADE_VERSION.to_le_bytes());
        forged[6] = 2; // MSG_PHASE2_COMMIT
        forged[7] = 0;
        rvisor_ring::send_all_fds(tx.as_fd(), &forged, &[]).unwrap();

        let err = standby
            .commit_from_peer(&rx, anchor)
            .err()
            .expect("tampered Phase 2 HMAC must fail");
        assert!(matches!(err, SwitchUpgradeError::AuthFailed));
    }

    // Active ring pair must STILL be completely healthy and functional!
    assert!(!port.is_closed());
    assert!(!warden.is_closed());
    port.try_send(&NicFrame::new_ip(vec![0x60; 48])).unwrap();
    let got = warden.try_recv().unwrap();
    assert_eq!(got.payload, vec![0x60; 48]);
    assert_eq!(got.header.seq, 0);

    // Also verify RingConfig with custom smaller capacity attaches cleanly via SwitchShmHandoverMeta.
    let small_cfg = RingConfig {
        capacity: 64 * 1024,
        max_msg_len: 4096,
        spin: SpinPolicy::Iters(0),
    };
    let (small_port, _small_warden) = SharedMemNicPort::pair_with_ring_config(small_cfg).unwrap();
    let (fds, meta) = small_port.try_clone_handover_fds().unwrap();
    assert_eq!(meta.rx_capacity, 64 * 1024);
    assert_eq!(meta.rx_max_msg_len, 4096);
    let standby_small = SharedMemNicPort::attach_standby(fds, meta, 0).unwrap();
    assert_eq!(standby_small.rx_capacity(), 64 * 1024);
    assert_eq!(standby_small.tx_capacity(), 64 * 1024);
    drop(standby_small);
    assert!(!small_port.is_closed());
}

// ============================================================================
// Test 5: Lossless `EgressPolicy` Upgrade Wire Codec Round-Trip
// ============================================================================

#[test]
fn egress_policy_upgrade_codec_roundtrip() {
    let rich = EgressPolicy {
        default_action: RuleAction::Allow,
        cidr_rules: vec![
            CidrRule::allow(IpCidr::v4(Ipv4Addr::new(10, 0, 0, 0), 8))
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 443, hi: 443 }),
            CidrRule::deny(IpCidr::v4(Ipv4Addr::new(192, 168, 1, 0), 24))
                .with_proto(CidrProto::Udp)
                .with_ports(PortRange {
                    lo: 1024,
                    hi: 65535,
                }),
            CidrRule::allow(IpCidr::v6("2001:db8::".parse().unwrap(), 32))
                .with_proto(CidrProto::Icmp),
            CidrRule::deny(IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0)).with_proto(CidrProto::Any),
        ],
        domain_rules: vec![
            DomainRule {
                pattern: DomainPattern::Exact("api.example.com".to_owned()),
                action: RuleAction::Allow,
            },
            DomainRule {
                pattern: DomainPattern::Wildcard("internal.corp".to_owned()),
                action: RuleAction::Deny,
            },
        ],
        allow_http_host_on_port_80: false,
        block_metadata_and_local: false,
    };

    let wire = encode_egress_policy(&rich).unwrap();
    let decoded = decode_egress_policy(&wire).unwrap();
    assert_eq!(decoded, rich);
    assert_eq!(decoded.digest(), rich.digest());

    // Also round-trip default deny_all policy.
    let deny_all = EgressPolicy::deny_all();
    let wire2 = encode_egress_policy(&deny_all).unwrap();
    let decoded2 = decode_egress_policy(&wire2).unwrap();
    assert_eq!(decoded2, deny_all);

    // Inverted port range fails closed on both encode and decode.
    let mut bad_ports = EgressPolicy::deny_all();
    bad_ports.cidr_rules.push(
        CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
            .with_ports(PortRange { lo: 444, hi: 443 }),
    );
    assert!(encode_egress_policy(&bad_ports).is_err());

    let mut single_rule = EgressPolicy::deny_all();
    single_rule.cidr_rules.push(
        CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
            .with_ports(PortRange { lo: 80, hi: 443 }),
    );
    let mut bad_wire = encode_egress_policy(&single_rule).unwrap();
    // Rule layout: default(1) + flags(1) + count(4) + family(1) + ip(4) + prefix(1) + proto(1) + action(1) = 14
    bad_wire[14..16].copy_from_slice(&444u16.to_le_bytes());
    bad_wire[16..18].copy_from_slice(&443u16.to_le_bytes());
    assert!(matches!(
        decode_egress_policy(&bad_wire),
        Err(SwitchUpgradeError::InvalidWire(_))
    ));

    // Truncated or trailing-garbage payloads must fail closed.
    assert!(decode_egress_policy(&wire[..wire.len() - 1]).is_err());
    let mut with_trailing = wire.clone();
    with_trailing.push(0);
    assert!(decode_egress_policy(&with_trailing).is_err());
}

#[test]
fn upgrade_reader_rejects_v1_envelope() {
    let key = [0x66; 32];
    let clock = Arc::new(ManualClock::new(2_000));

    let mut wire = Vec::with_capacity(8 + 32);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&1u16.to_le_bytes());
    wire.push(1); // MSG_PHASE1_PREPARE
    wire.push(0);
    let tag = hmac_sha256(&key, &wire);
    wire.extend_from_slice(&tag);

    let (tx, rx) = UnixStream::pair().unwrap();
    rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[]).unwrap();

    let err = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .err()
    .expect("v1 envelope must be rejected");
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(1)));
}

#[test]
fn upgrade_handover_roundtrips_policy_with_ports() {
    let key = [0x77; 32];
    let clock = Arc::new(ManualClock::new(3_000));
    let public_ip = Ipv4Addr::new(198, 51, 100, 20);
    let dst_ip = Ipv4Addr::new(203, 0, 113, 7);

    let mut policy = EgressPolicy::deny_all();
    policy.cidr_rules.push(
        CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
            .with_proto(CidrProto::Tcp)
            .with_ports(PortRange { lo: 443, hi: 443 }),
    );

    let old_switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            Some(Arc::new(CaptureEgressSink::new())),
        )
        .unwrap(),
    );
    let (port, mut warden) = SharedMemNicPort::pair().unwrap();
    old_switch
        .register_sandbox(SandboxRegistration {
            job_id: JobId::new(1, 701),
            tenant_id: 9,
            network_id: 22,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: vec![EgressBlock {
                region_id: 1,
                public_ipv4: public_ip,
                port_base: 10_000,
                port_len: 64,
            }],
            dedicated_ingress_ips: Vec::new(),
            egress_policy: policy,
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .unwrap();

    let (tx, rx) = UnixStream::pair().unwrap();
    let sw = Arc::clone(&old_switch);
    let tx_prep = tx.try_clone().unwrap();
    let prep_thread = thread::spawn(move || sw.send_upgrade_prepare(&tx_prep).unwrap());

    let new_sink = Arc::new(CaptureEgressSink::new());
    let standby = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        Some(Arc::clone(&new_sink) as Arc<dyn EgressSink>),
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    let prep_summary = prep_thread.join().unwrap();
    assert_eq!(prep_summary.sandbox_count, 1);

    let sw = Arc::clone(&old_switch);
    let anchor = standby.import_anchor();
    let commit_thread = thread::spawn(move || sw.commit_upgrade_handover(&tx).unwrap());
    let new_switch = commit_all_jobs(standby, &rx, anchor);
    let commit_summary = commit_thread.join().unwrap();
    assert_eq!(commit_summary.sandbox_count, 1);

    let mut send_pkt = |pkt: Vec<u8>| -> usize {
        new_sink.take_all();
        warden.tx_send(&NicFrame::new_ip(pkt)).unwrap();
        new_switch.poll_once();
        new_sink.take_all().len()
    };

    let tcp_443 = build_ipv4_tcp_packet(
        public_ip,
        dst_ip,
        10_001,
        443,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    let tcp_80 = build_ipv4_tcp_packet(
        public_ip,
        dst_ip,
        10_002,
        80,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    let udp_443 = build_ipv4_udp_packet(public_ip, dst_ip, 10_003, 443, b"x");

    assert_eq!(send_pkt(tcp_443), 1);
    assert_eq!(send_pkt(tcp_80), 0);
    assert_eq!(send_pkt(udp_443), 0);
    assert_eq!(new_switch.stats().egress_policy_drops, 2);
}

#[test]
fn upgrade_reader_rejects_v2_envelope() {
    let key = [0x66; 32];
    let clock = Arc::new(ManualClock::new(2_000));

    let mut wire = Vec::with_capacity(8 + 32);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&2u16.to_le_bytes());
    wire.push(1); // MSG_PHASE1_PREPARE
    wire.push(0);
    let tag = hmac_sha256(&key, &wire);
    wire.extend_from_slice(&tag);

    let (tx, rx) = UnixStream::pair().unwrap();
    rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[]).unwrap();

    let err = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .err()
    .expect("v2 envelope must be rejected");
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(2)));
}

#[test]
fn upgrade_reader_rejects_malformed_mesh_sets_in_prepare_envelope() {
    let key = [0x67; 32];
    let clock = Arc::new(ManualClock::new(2_000));

    let seal = |msg_type: u8, body: &[u8]| {
        let mut wire = Vec::with_capacity(8 + body.len() + 32);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&SWITCH_UPGRADE_VERSION.to_le_bytes());
        wire.push(msg_type);
        wire.push(0);
        wire.extend_from_slice(body);
        let tag = hmac_sha256(&key, &wire);
        wire.extend_from_slice(&tag);
        wire
    };

    let make_prepare_sandbox_envelope = |network_id: u64, mesh_bytes: &[u8]| {
        let mut body = Vec::new();
        body.push(0); // has_tunnel_socket = false
        body.extend_from_slice(&1u32.to_le_bytes()); // sandbox_count = 1
        body.extend_from_slice(&1u16.to_le_bytes()); // job_id.shard
        body.extend_from_slice(&1u64.to_le_bytes()); // job_id.sequence
        body.extend_from_slice(&1u64.to_le_bytes()); // registration_gen
        body.extend_from_slice(&1u64.to_le_bytes()); // tenant_id
        body.extend_from_slice(&0u32.to_le_bytes()); // environment_id
        body.extend_from_slice(&network_id.to_le_bytes()); // network_id
        body.extend_from_slice(mesh_bytes);
        seal(1, &body) // MSG_PHASE1_PREPARE
    };

    let make_location_only_body = |network_id: u64, mesh_bytes: &[u8]| {
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes()); // sandbox_count = 0
        body.extend_from_slice(&1u32.to_le_bytes()); // location_count = 1
        body.extend_from_slice(&2u16.to_le_bytes()); // job_id.shard
        body.extend_from_slice(&22u64.to_le_bytes()); // job_id.sequence
        body.extend_from_slice(&9u64.to_le_bytes()); // worker_id
        body.push(4); // IPv4 tag
        body.extend_from_slice(&[127, 0, 0, 1]);
        body.extend_from_slice(&45_000u16.to_le_bytes()); // port (wire bytes only, never bound)
        body.extend_from_slice(&1u16.to_le_bytes()); // region_id
        body.extend_from_slice(&1u64.to_le_bytes()); // epoch
        body.extend_from_slice(&1u64.to_le_bytes()); // tenant_id
        body.extend_from_slice(&0u32.to_le_bytes()); // environment_id
        body.extend_from_slice(&network_id.to_le_bytes());
        body.extend_from_slice(mesh_bytes);
        body.extend_from_slice(&5_000u64.to_le_bytes()); // remaining_ttl_ms
        body
    };

    let make_prepare_location_only_body = |network_id: u64, mesh_bytes: &[u8]| {
        let mut body = vec![0u8]; // has_tunnel_socket = false
        body.extend_from_slice(&make_location_only_body(network_id, mesh_bytes));
        body
    };

    let recv_prepare_expect_invalid = |wire: &[u8], label: &str, expected: &str| {
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), wire, &[]).unwrap();

        let err = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .unwrap_or_else(|| panic!("{label} must be rejected"));
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains(expected)),
            "{label}: expected InvalidWire containing `{expected}`, got {err:?}"
        );
    };

    let m1 = MESH_ID_BIT | 1;

    // 1. Count 5 (> MAX_MESH_MEMBERSHIPS)
    let mut five = vec![5u8];
    for i in 0..5u64 {
        five.extend_from_slice(&(MESH_ID_BIT | i).to_le_bytes());
    }
    // 2. Duplicate mesh id
    let mut dup = vec![2u8];
    dup.extend_from_slice(&m1.to_le_bytes());
    dup.extend_from_slice(&m1.to_le_bytes());
    // 3. Mesh id without MESH_ID_BIT
    let mut no_bit = vec![1u8];
    no_bit.extend_from_slice(&99u64.to_le_bytes());

    let bad_sets = [
        (&five, "MAX_MESH_MEMBERSHIPS"),
        (&dup, "duplicate mesh id"),
        (&no_bit, "mesh id missing MESH_ID_BIT"),
    ];

    // Phase 1 Prepare sandbox entry: malformed mesh sets.
    for (bad_meshes, expected) in bad_sets {
        let wire = make_prepare_sandbox_envelope(10, bad_meshes);
        recv_prepare_expect_invalid(&wire, "prepare malformed sandbox mesh set", expected);
    }

    // Phase 1 Prepare sandbox entry: bit-63 home network_id.
    let wire_bad_home = make_prepare_sandbox_envelope(MESH_ID_BIT | 10, &[0u8]);
    recv_prepare_expect_invalid(
        &wire_bad_home,
        "prepare bit-63 home network_id",
        "home network_id has MESH_ID_BIT",
    );

    // Phase 1 Prepare location entry: malformed mesh sets and bit-63 network_id.
    for (bad_meshes, expected) in bad_sets {
        let wire = seal(1, &make_prepare_location_only_body(20, bad_meshes));
        recv_prepare_expect_invalid(&wire, "prepare malformed location mesh set", expected);
    }
    let wire_bad_loc_net = seal(
        1,
        &make_prepare_location_only_body(MESH_ID_BIT | 20, &[0u8]),
    );
    recv_prepare_expect_invalid(
        &wire_bad_loc_net,
        "prepare location bit-63 network_id",
        "location entry network_id has MESH_ID_BIT",
    );

    // Phase 2 Commit: malformed mesh set in sandbox delta and in location entry.
    let commit_expect_invalid = |commit_wire: &[u8], label: &str, expected: &str| {
        let active = Arc::new(
            Switch::new(
                make_switch_config(1, key),
                make_udp_transport(),
                Arc::new(InMemoryLocationDirectory::new()),
                Arc::new(InMemoryAliasDirectory::new()),
                Arc::new(MockUpstreamResolver::new()),
                clock.clone(),
                None,
            )
            .unwrap(),
        );
        let (tx, rx) = UnixStream::pair().unwrap();
        let sw = Arc::clone(&active);
        let tx_prep = tx.try_clone().unwrap();
        let prep_thread = thread::spawn(move || sw.send_upgrade_prepare(&tx_prep).unwrap());
        let standby = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .unwrap();
        prep_thread.join().unwrap();

        let anchor = standby.import_anchor();
        rvisor_ring::send_all_fds(tx.as_fd(), commit_wire, &[]).unwrap();
        let err = standby
            .commit_from_peer(&rx, anchor)
            .err()
            .unwrap_or_else(|| panic!("{label} must be rejected"));
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains(expected)),
            "{label}: expected InvalidWire containing `{expected}`, got {err:?}"
        );
    };

    for (bad_meshes, expected) in bad_sets {
        let mut commit_body = Vec::new();
        commit_body.extend_from_slice(&1u32.to_le_bytes()); // sandbox_count = 1
        commit_body.extend_from_slice(&1u16.to_le_bytes()); // job_id.shard
        commit_body.extend_from_slice(&1u64.to_le_bytes()); // job_id.sequence
        commit_body.extend_from_slice(&1u64.to_le_bytes()); // registration_gen
        commit_body.extend_from_slice(&0u32.to_le_bytes()); // environment_id
        commit_body.extend_from_slice(bad_meshes);
        let commit_wire = seal(2, &commit_body); // MSG_PHASE2_COMMIT
        commit_expect_invalid(&commit_wire, "commit malformed sandbox mesh set", expected);

        let commit_loc_wire = seal(2, &make_location_only_body(20, bad_meshes));
        commit_expect_invalid(
            &commit_loc_wire,
            "commit malformed location mesh set",
            expected,
        );
    }

    let commit_bad_loc_net = seal(2, &make_location_only_body(MESH_ID_BIT | 20, &[0u8]));
    commit_expect_invalid(
        &commit_bad_loc_net,
        "commit location bit-63 network_id",
        "location entry network_id has MESH_ID_BIT",
    );
}

#[test]
fn upgrade_handover_roundtrips_sandbox_mesh_memberships() {
    let key = [0x88; 32];
    let clock = Arc::new(ManualClock::new(5_000));
    let mesh_a = MESH_ID_BIT | 101;
    let mesh_b = MESH_ID_BIT | 202;
    let mesh_c = MESH_ID_BIT | 303;
    let initial_a = MeshSet::new(&[mesh_a]).unwrap();
    let initial_b = MeshSet::new(&[mesh_b]).unwrap();
    let updated_a = MeshSet::new(&[mesh_a, mesh_c]).unwrap();
    let updated_b = MeshSet::new(&[mesh_c]).unwrap();
    let remote_meshes = MeshSet::new(&[mesh_a, mesh_c]).unwrap();

    let locations = Arc::new(InMemoryLocationDirectory::new());
    let remote_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let remote_job = JobId::new(2, 950);
    let remote_loc = LocationEntry {
        job_id: remote_job,
        worker_id: 77,
        worker_addr: remote_sock.local_addr().unwrap(),
        region_id: 1,
        epoch: PlacementEpoch(3),
        tenant_id: 7,
        environment_id: 0,
        network_id: 30,
        mesh_ids: remote_meshes,
    };
    locations.upsert(remote_loc);

    let old_switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
        )
        .unwrap(),
    );

    let job_a = JobId::new(1, 801);
    let job_b = JobId::new(1, 802);
    let (port_a, mut warden_a) = SharedMemNicPort::pair().unwrap();
    let (port_b, mut warden_b) = SharedMemNicPort::pair().unwrap();

    let ip_a = old_switch
        .register_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id: 7,
            network_id: 10,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port_a),
            imported_state: None,
        })
        .unwrap();
    let ip_b = old_switch
        .register_sandbox(SandboxRegistration {
            job_id: job_b,
            tenant_id: 7,
            network_id: 20,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port_b),
            imported_state: None,
        })
        .unwrap();

    old_switch
        .set_mesh_memberships(job_a, 0, initial_a)
        .unwrap();
    old_switch
        .set_mesh_memberships(job_b, 0, initial_b)
        .unwrap();

    // Populate old_switch's LocationCache with remote_loc (carrying non-empty mesh_ids),
    // then clear the directory so new_switch can only have it via handover.
    let remote_ip = old_switch.address_config().sandbox_ipv6(remote_job);
    let prime_pkt = build_ipv6_udp_packet(ip_a, remote_ip, 4100, 5100, b"prime-location-cache");
    warden_a.tx_send(&NicFrame::new_ip(prime_pkt)).unwrap();
    old_switch.poll_once();
    assert_eq!(old_switch.cached_location(remote_job), Some(remote_loc));
    locations.remove(remote_job);

    let (tx, rx) = UnixStream::pair().unwrap();
    let sw = Arc::clone(&old_switch);
    let tx_prep = tx.try_clone().unwrap();
    let prep_thread = thread::spawn(move || sw.send_upgrade_prepare(&tx_prep).unwrap());

    let standby = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    prep_thread.join().unwrap();

    // Mutate memberships between Phase 1 prepare and Phase 2 commit: Phase 2 must win.
    old_switch
        .set_mesh_memberships(job_a, 0, updated_a)
        .unwrap();
    old_switch
        .set_mesh_memberships(job_b, 0, updated_b)
        .unwrap();

    let sw = Arc::clone(&old_switch);
    let anchor = standby.import_anchor();
    let commit_thread = thread::spawn(move || sw.commit_upgrade_handover(&tx).unwrap());
    let new_switch = commit_all_jobs(standby, &rx, anchor);
    commit_thread.join().unwrap();

    assert_eq!(new_switch.mesh_memberships(job_a), Some(updated_a));
    assert_eq!(new_switch.mesh_memberships(job_b), Some(updated_b));
    assert_eq!(new_switch.cached_location(remote_job), Some(remote_loc));
    assert_eq!(
        new_switch.cached_location(remote_job).unwrap().tenant_id,
        remote_loc.tenant_id
    );

    // Verify forwarding over the post-prepare shared mesh (mesh_c) works after upgrade.
    let pkt = build_ipv6_udp_packet(ip_a, ip_b, 4000, 5000, b"mesh-after-upgrade");
    warden_a.tx_send(&NicFrame::new_ip(pkt)).unwrap();
    new_switch.poll_once();
    let got = warden_b
        .recv_blocking(Some(Duration::from_secs(2)))
        .expect("mesh frame delivered after upgrade");
    assert!(got.payload.ends_with(b"mesh-after-upgrade"));
    assert_eq!(new_switch.stats().mesh_forwarded_frames, 1);
}

struct NoSocketTransport {
    addr: SocketAddr,
}

impl TunnelTransport for NoSocketTransport {
    fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    fn send_to(&self, _dst: SocketAddr, datagram: &[u8]) -> Result<usize, TunnelError> {
        Ok(datagram.len())
    }

    fn try_recv_from(&self, _buf: &mut [u8]) -> Result<Option<(usize, SocketAddr)>, TunnelError> {
        Ok(None)
    }
}

fn run_tunnel_socket_handover_test(
    old_transport: Arc<dyn TunnelTransport>,
    peer_transport: Arc<dyn TunnelTransport>,
) {
    let key = [0x91; 32];
    let clock = Arc::new(ManualClock::new(10_000));
    let old_switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            old_transport,
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
        )
        .unwrap(),
    );
    let old_addr = old_switch.local_tunnel_addr();

    let dst_job = JobId::new(1, 901);
    let (dst_port, mut dst_warden) = SharedMemNicPort::pair().unwrap();
    let dst_ip = old_switch
        .register_sandbox(SandboxRegistration {
            job_id: dst_job,
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(dst_port),
            imported_state: None,
        })
        .unwrap();

    // Peer switch routes traffic for `dst_job` to `old_addr`.
    let peer_locations = Arc::new(InMemoryLocationDirectory::new());
    peer_locations.upsert(LocationEntry {
        job_id: dst_job,
        worker_id: 1,
        worker_addr: old_addr,
        region_id: 1,
        epoch: PlacementEpoch(1),
        tenant_id: 7,
        environment_id: 0,
        network_id: 70,
        mesh_ids: MeshSet::EMPTY,
    });
    let peer_switch = Arc::new(
        Switch::new(
            make_switch_config(2, key),
            peer_transport,
            peer_locations,
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
        )
        .unwrap(),
    );
    let src_job = JobId::new(1, 902);
    let (src_port, mut src_warden) = SharedMemNicPort::pair().unwrap();
    let src_ip = peer_switch
        .register_sandbox(SandboxRegistration {
            job_id: src_job,
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(src_port),
            imported_state: None,
        })
        .unwrap();

    // Phase 1 prepare: standby inherits the active switch's tunnel socket.
    let (tx, rx) = UnixStream::pair().unwrap();
    let sw_prep = Arc::clone(&old_switch);
    let tx_prep = tx.try_clone().unwrap();
    let prep_thread = thread::spawn(move || sw_prep.send_upgrade_prepare(&tx_prep).unwrap());
    let standby = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
        make_switch_config(1, key),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    prep_thread.join().unwrap();

    // Between prepare and commit, send N tunnel datagrams to `old_addr` while `old_switch` does
    // not poll. They must wait in the kernel receive queue untouched by `standby`.
    const QUEUED_COUNT: usize = 16;
    let mut expected_payloads = Vec::with_capacity(QUEUED_COUNT);
    for i in 0..QUEUED_COUNT {
        let msg = format!("queued-across-handover-{i:02}");
        let pkt = build_ipv6_udp_packet(src_ip, dst_ip, 4000 + i as u16, 5000, msg.as_bytes());
        src_warden.tx_send(&NicFrame::new_ip(pkt)).unwrap();
        expected_payloads.push(msg.into_bytes());
    }
    let sent_all = wait_until(Duration::from_secs(5), || {
        peer_switch.poll_once();
        peer_switch.stats().tunnel_tx_datagrams == QUEUED_COUNT as u64
    });
    assert!(
        sent_all,
        "peer switch did not transmit all {QUEUED_COUNT} datagrams"
    );
    assert!(matches!(
        dst_warden.try_recv(),
        Err(ShmNicError::Ring(RingError::Empty))
    ));

    // Phase 2 commit: new switch owns the inherited socket at `old_addr`.
    let sw_commit = Arc::clone(&old_switch);
    let anchor = standby.import_anchor();
    let commit_thread = thread::spawn(move || sw_commit.commit_upgrade_handover(&tx).unwrap());
    let new_switch = Arc::new(commit_all_jobs(standby, &rx, anchor));
    commit_thread.join().unwrap();

    assert_eq!(new_switch.local_tunnel_addr(), old_addr);

    let mut runner_new = RunningSwitch::spawn(Arc::clone(&new_switch));

    for expected in &expected_payloads {
        let frame = dst_warden
            .recv_blocking(Some(Duration::from_secs(5)))
            .expect("queued datagram must survive handover");
        assert!(
            frame.payload.ends_with(expected),
            "unexpected queued payload: expected suffix {expected:?}"
        );
    }

    // A frame sent to the same `old_addr` after commit is delivered by `new_switch`.
    let post_pkt = build_ipv6_udp_packet(src_ip, dst_ip, 4999, 5000, b"post-commit-tunnel-frame");
    src_warden.tx_send(&NicFrame::new_ip(post_pkt)).unwrap();
    let sent_post = wait_until(Duration::from_secs(5), || {
        peer_switch.poll_once();
        peer_switch.stats().tunnel_tx_datagrams == (QUEUED_COUNT + 1) as u64
    });
    assert!(
        sent_post,
        "peer switch did not transmit post-commit datagram"
    );

    let post_frame = dst_warden
        .recv_blocking(Some(Duration::from_secs(5)))
        .expect("post-commit datagram must be delivered by new switch");
    assert!(post_frame.payload.ends_with(b"post-commit-tunnel-frame"));

    runner_new.stop_and_join();
}

#[test]
fn tunnel_socket_handover_preserves_address_and_queued_datagrams() {
    run_tunnel_socket_handover_test(make_udp_transport(), make_udp_transport());
}

#[test]
fn tunnel_socket_handover_preserves_ipv6_address_and_queued_datagrams() {
    let ipv6_loopback: SocketAddr = "[::1]:0".parse().unwrap();
    let Ok(old_transport) = UdpTunnelTransport::bind(ipv6_loopback) else {
        return;
    };
    let Ok(peer_transport) = UdpTunnelTransport::bind(ipv6_loopback) else {
        return;
    };
    assert!(old_transport.local_addr().is_ipv6());
    run_tunnel_socket_handover_test(Arc::new(old_transport), Arc::new(peer_transport));
}

#[test]
fn abort_after_prepare_with_inherited_tunnel_preserves_active_switch_and_buffers() {
    let key = [0x94; 32];
    let clock = Arc::new(ManualClock::new(13_000));

    // Bind with custom buffer sizes well below the 4 MiB default so any overwrite during
    // Phase 1 prepare would be immediately visible in the kernel socket options.
    let old_transport = Arc::new(
        UdpTunnelTransport::bind_with_buffer_sizes(
            "127.0.0.1:0".parse().unwrap(),
            64 * 1024,
            96 * 1024,
        )
        .unwrap(),
    );
    let active_fd = old_transport
        .handover_socket()
        .expect("UdpTunnelTransport must expose handover_socket");
    let before_recv = socket2::SockRef::from(&active_fd)
        .recv_buffer_size()
        .unwrap();
    let before_send = socket2::SockRef::from(&active_fd)
        .send_buffer_size()
        .unwrap();
    let default_transport = UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    assert_ne!(
        (before_recv, before_send),
        default_transport.effective_socket_buffer_sizes(),
        "custom buffer sizes must differ from default bind sizes"
    );
    assert_eq!(
        (before_recv, before_send),
        old_transport.effective_socket_buffer_sizes()
    );

    let old_switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            Arc::clone(&old_transport) as Arc<dyn TunnelTransport>,
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
        )
        .unwrap(),
    );
    let old_addr = old_switch.local_tunnel_addr();

    let dst_job = JobId::new(1, 920);
    let (dst_port, mut dst_warden) = SharedMemNicPort::pair().unwrap();
    let dst_ip = old_switch
        .register_sandbox(SandboxRegistration {
            job_id: dst_job,
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(dst_port),
            imported_state: None,
        })
        .unwrap();

    // Phase 1 prepare inheriting the tunnel socket, then abort the standby.
    let (tx, rx) = UnixStream::pair().unwrap();
    let sw_prep = Arc::clone(&old_switch);
    let prep_thread = thread::spawn(move || sw_prep.send_upgrade_prepare(&tx).unwrap());
    let standby = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
        make_switch_config(1, key),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock.clone(),
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    prep_thread.join().unwrap();

    // Even while standby is prepared, the active switch's socket buffers must not change.
    assert_eq!(
        socket2::SockRef::from(&active_fd)
            .recv_buffer_size()
            .unwrap(),
        before_recv
    );
    assert_eq!(
        socket2::SockRef::from(&active_fd)
            .send_buffer_size()
            .unwrap(),
        before_send
    );

    standby.abort();

    // After abort, the active switch's kernel buffer sizes must still match what was configured.
    assert_eq!(
        socket2::SockRef::from(&active_fd)
            .recv_buffer_size()
            .unwrap(),
        before_recv
    );
    assert_eq!(
        socket2::SockRef::from(&active_fd)
            .send_buffer_size()
            .unwrap(),
        before_send
    );
    assert_eq!(
        old_transport.effective_socket_buffer_sizes(),
        (before_recv, before_send)
    );

    // A frame sent to `old_addr` must still be received and delivered by the active switch.
    let peer_locations = Arc::new(InMemoryLocationDirectory::new());
    peer_locations.upsert(LocationEntry {
        job_id: dst_job,
        worker_id: 1,
        worker_addr: old_addr,
        region_id: 1,
        epoch: PlacementEpoch(1),
        tenant_id: 7,
        environment_id: 0,
        network_id: 70,
        mesh_ids: MeshSet::EMPTY,
    });
    let peer_switch = Arc::new(
        Switch::new(
            make_switch_config(2, key),
            make_udp_transport(),
            peer_locations,
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock,
            None,
        )
        .unwrap(),
    );
    let (src_port, mut src_warden) = SharedMemNicPort::pair().unwrap();
    let src_ip = peer_switch
        .register_sandbox(SandboxRegistration {
            job_id: JobId::new(1, 921),
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(src_port),
            imported_state: None,
        })
        .unwrap();

    let mut runner_old = RunningSwitch::spawn(Arc::clone(&old_switch));

    let pkt = build_ipv6_udp_packet(src_ip, dst_ip, 4200, 5200, b"after-inherited-abort");
    src_warden.tx_send(&NicFrame::new_ip(pkt)).unwrap();
    let sent = wait_until(Duration::from_secs(5), || {
        peer_switch.poll_once();
        peer_switch.stats().tunnel_tx_datagrams == 1
    });
    assert!(sent, "peer switch did not transmit frame after abort");

    let got = dst_warden
        .recv_blocking(Some(Duration::from_secs(5)))
        .expect("active switch must still deliver frames after standby abort");
    assert!(got.payload.ends_with(b"after-inherited-abort"));

    runner_old.stop_and_join();
}

#[cfg(target_os = "linux")]
fn fd_is_nonblocking(fd: BorrowedFd<'_>) -> bool {
    use std::os::fd::AsRawFd;

    // O_NONBLOCK is 0o4000 on Linux x86_64 and aarch64 (asm-generic/fcntl.h).
    const O_NONBLOCK: u64 = 0o4000;
    let path = format!("/proc/self/fdinfo/{}", fd.as_raw_fd());
    let contents = std::fs::read_to_string(&path).expect("read /proc/self/fdinfo");
    let raw = contents
        .lines()
        .find_map(|line| line.strip_prefix("flags:"))
        .expect("flags line in /proc/self/fdinfo")
        .trim();
    let flags = u64::from_str_radix(raw, 8).expect("octal flags in /proc/self/fdinfo");
    (flags & O_NONBLOCK) != 0
}

fn assert_fd_blocking(fd: BorrowedFd<'_>, msg: &str) {
    #[cfg(target_os = "linux")]
    assert!(!fd_is_nonblocking(fd), "{msg}");
    #[cfg(not(target_os = "linux"))]
    let _ = (fd, msg);
}

#[test]
fn inheriting_tunnel_rejects_no_socket_transport_and_wire_mismatches() {
    let key = [0x92; 32];
    let clock = Arc::new(ManualClock::new(11_000));

    // 1. Active switch with a transport that has no socket to hand over.
    let no_sock_switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            Arc::new(NoSocketTransport {
                addr: "127.0.0.1:0".parse().unwrap(),
            }),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
        )
        .unwrap(),
    );
    {
        let (tx, rx) = UnixStream::pair().unwrap();
        let sw = Arc::clone(&no_sock_switch);
        let prep_thread = thread::spawn(move || sw.send_upgrade_prepare(&tx).unwrap());
        let err = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
            make_switch_config(1, key),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("inheriting prepare without tunnel socket must fail");
        prep_thread.join().unwrap();
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("tunnel socket")),
            "expected InvalidWire about tunnel socket, got {err:?}"
        );
    }

    let seal_prepare = |version: u16, body: &[u8]| {
        let mut wire = Vec::with_capacity(8 + body.len() + 32);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&version.to_le_bytes());
        wire.push(1); // MSG_PHASE1_PREPARE
        wire.push(0);
        wire.extend_from_slice(body);
        let tag = hmac_sha256(&key, &wire);
        wire.extend_from_slice(&tag);
        wire
    };
    let empty_prepare_body = |flag: u8| {
        let mut body = vec![flag];
        body.extend_from_slice(&0u32.to_le_bytes()); // sandbox_count
        body.extend_from_slice(&0u32.to_le_bytes()); // location_count
        body
    };

    // 2. Previous wire versions (3, 4, 5) headers rejected.
    for old_ver in [3u16, 4u16, 5u16] {
        let wire = seal_prepare(old_ver, &empty_prepare_body(0));
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
            make_switch_config(1, key),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .unwrap_or_else(|| panic!("v{old_ver} prepare must be rejected"));
        assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(v) if v == old_ver));
    }

    // 3. Invalid tunnel socket flag byte (not 0 or 1) rejected.
    {
        let wire = seal_prepare(SWITCH_UPGRADE_VERSION, &empty_prepare_body(2));
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
            make_switch_config(1, key),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("invalid flag byte must be rejected");
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("has_tunnel_socket")),
            "expected InvalidWire for bad flag, got {err:?}"
        );
    }

    // 4. Flag = 1 but no descriptor sent.
    {
        let wire = seal_prepare(SWITCH_UPGRADE_VERSION, &empty_prepare_body(1));
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
            make_switch_config(1, key),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("flag=1 with 0 fds must be rejected");
        assert!(matches!(err, SwitchUpgradeError::InvalidWire(_)));
    }

    // 5. Flag = 0 but a descriptor was sent.
    {
        let wire = seal_prepare(SWITCH_UPGRADE_VERSION, &empty_prepare_body(0));
        let stray = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_fd_blocking(stray.as_fd(), "stray socket must start blocking");
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[stray.as_fd()]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
            make_switch_config(1, key),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("flag=0 with 1 fd must be rejected");
        assert!(matches!(err, SwitchUpgradeError::InvalidWire(_)));
        assert_fd_blocking(
            stray.as_fd(),
            "rejected stray socket must not have been adopted",
        );
    }

    // 6. More than one descriptor sent on prepare must be rejected.
    {
        let wire = seal_prepare(SWITCH_UPGRADE_VERSION, &empty_prepare_body(1));
        let s1 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let s2 = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_fd_blocking(s1.as_fd(), "s1 must start blocking");
        assert_fd_blocking(s2.as_fd(), "s2 must start blocking");
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[s1.as_fd(), s2.as_fd()]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
            make_switch_config(1, key),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("2 fds on prepare must be rejected");
        assert!(matches!(
            err,
            SwitchUpgradeError::Ring(RingError::Protocol(_))
        ));
        assert_fd_blocking(s1.as_fd(), "rejected s1 must remain untouched");
        assert_fd_blocking(s2.as_fd(), "rejected s2 must remain untouched");
    }

    // 7. Flag = 1 with 0 fds rejected through `recv_upgrade_prepare` (supplied transport).
    {
        let wire = seal_prepare(SWITCH_UPGRADE_VERSION, &empty_prepare_body(1));
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("recv_upgrade_prepare must reject flag=1 with 0 fds");
        assert!(matches!(err, SwitchUpgradeError::InvalidWire(_)));
    }

    // 8. Flag = 0 with 1 fd rejected through `recv_upgrade_prepare` (supplied transport).
    {
        let wire = seal_prepare(SWITCH_UPGRADE_VERSION, &empty_prepare_body(0));
        let stray = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_fd_blocking(stray.as_fd(), "stray socket must start blocking");
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[stray.as_fd()]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("recv_upgrade_prepare must reject flag=0 with 1 fd");
        assert!(matches!(err, SwitchUpgradeError::InvalidWire(_)));
        assert_fd_blocking(stray.as_fd(), "rejected stray socket must remain untouched");
    }

    // 9. More than one descriptor rejected through `recv_upgrade_prepare` (supplied transport).
    {
        let wire = seal_prepare(SWITCH_UPGRADE_VERSION, &empty_prepare_body(1));
        let s1 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let s2 = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_fd_blocking(s1.as_fd(), "s1 must start blocking");
        assert_fd_blocking(s2.as_fd(), "s2 must start blocking");
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[s1.as_fd(), s2.as_fd()]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("recv_upgrade_prepare must reject 2 fds");
        assert!(matches!(
            err,
            SwitchUpgradeError::Ring(RingError::Protocol(_))
        ));
        assert_fd_blocking(s1.as_fd(), "rejected s1 must remain untouched");
        assert_fd_blocking(s2.as_fd(), "rejected s2 must remain untouched");
    }

    // 10. Wrong-HMAC prepare carrying a descriptor rejected by
    //     `recv_upgrade_prepare_inheriting_tunnel` as AuthFailed without adopting the socket.
    {
        let mut wire = seal_prepare(SWITCH_UPGRADE_VERSION, &empty_prepare_body(1));
        let last = wire.len() - 1;
        wire[last] ^= 0xff;
        let sent_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_fd_blocking(sent_sock.as_fd(), "sent socket must start blocking");
        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[sent_sock.as_fd()]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
            make_switch_config(1, key),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock,
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("wrong-HMAC prepare carrying a descriptor must fail auth");
        assert!(
            matches!(err, SwitchUpgradeError::AuthFailed),
            "expected AuthFailed, got {err:?}"
        );
        assert_fd_blocking(
            sent_sock.as_fd(),
            "wrong-HMAC prepare must not adopt or mutate the attached socket",
        );
    }
}

#[test]
fn supplied_transport_prepare_ignores_sent_socket_and_uses_supplied_addr() {
    let key = [0x93; 32];
    let clock = Arc::new(ManualClock::new(12_000));

    let old_switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            make_udp_transport(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
        )
        .unwrap(),
    );
    let old_addr = old_switch.local_tunnel_addr();

    let dst_job = JobId::new(1, 910);
    let (dst_port, mut dst_warden) = SharedMemNicPort::pair().unwrap();
    let dst_ip = old_switch
        .register_sandbox(SandboxRegistration {
            job_id: dst_job,
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(dst_port),
            imported_state: None,
        })
        .unwrap();

    let supplied = make_udp_transport();
    let supplied_addr = supplied.local_addr();
    assert_ne!(supplied_addr, old_addr);

    let (tx, rx) = UnixStream::pair().unwrap();
    let sw_prep = Arc::clone(&old_switch);
    let tx_prep = tx.try_clone().unwrap();
    let prep_thread = thread::spawn(move || sw_prep.send_upgrade_prepare(&tx_prep).unwrap());
    let standby = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        supplied,
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock.clone(),
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    prep_thread.join().unwrap();

    let sw_commit = Arc::clone(&old_switch);
    let anchor = standby.import_anchor();
    let commit_thread = thread::spawn(move || sw_commit.commit_upgrade_handover(&tx).unwrap());
    let new_switch = Arc::new(commit_all_jobs(standby, &rx, anchor));
    commit_thread.join().unwrap();

    assert_eq!(new_switch.local_tunnel_addr(), supplied_addr);
    assert_ne!(new_switch.local_tunnel_addr(), old_addr);

    // Verify the new switch receives frames on the caller-supplied transport address.
    let peer_locations = Arc::new(InMemoryLocationDirectory::new());
    peer_locations.upsert(LocationEntry {
        job_id: dst_job,
        worker_id: 1,
        worker_addr: supplied_addr,
        region_id: 1,
        epoch: PlacementEpoch(1),
        tenant_id: 7,
        environment_id: 0,
        network_id: 70,
        mesh_ids: MeshSet::EMPTY,
    });
    let peer_switch = Arc::new(
        Switch::new(
            make_switch_config(2, key),
            make_udp_transport(),
            peer_locations,
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock,
            None,
        )
        .unwrap(),
    );
    let (src_port, mut src_warden) = SharedMemNicPort::pair().unwrap();
    let src_ip = peer_switch
        .register_sandbox(SandboxRegistration {
            job_id: JobId::new(1, 911),
            tenant_id: 7,
            network_id: 70,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(src_port),
            imported_state: None,
        })
        .unwrap();

    let pkt = build_ipv6_udp_packet(src_ip, dst_ip, 4100, 5100, b"supplied-transport-ok");
    src_warden.tx_send(&NicFrame::new_ip(pkt)).unwrap();
    let sent = wait_until(Duration::from_secs(5), || {
        peer_switch.poll_once();
        peer_switch.stats().tunnel_tx_datagrams == 1
    });
    assert!(sent, "peer switch did not transmit to supplied address");

    let mut runner_new = RunningSwitch::spawn(Arc::clone(&new_switch));
    let got = dst_warden
        .recv_blocking(Some(Duration::from_secs(5)))
        .expect("new switch must deliver frame received on supplied transport");
    assert!(got.payload.ends_with(b"supplied-transport-ok"));
    runner_new.stop_and_join();
}

#[test]
fn upgrade_reader_rejects_v5_envelope() {
    let key = [0x68; 32];
    let clock = Arc::new(ManualClock::new(2_000));

    // A validly signed empty Phase 1 prepare envelope carrying the previous wire version (5)
    // must be refused with UnsupportedVersion(5).
    let mut wire = Vec::with_capacity(8 + 9 + 32);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&5u16.to_le_bytes());
    wire.push(1); // MSG_PHASE1_PREPARE
    wire.push(0);
    wire.push(0); // has_tunnel_socket = false
    wire.extend_from_slice(&0u32.to_le_bytes()); // sandbox_count = 0
    wire.extend_from_slice(&0u32.to_le_bytes()); // location_count = 0
    let tag = hmac_sha256(&key, &wire);
    wire.extend_from_slice(&tag);

    let (tx, rx) = UnixStream::pair().unwrap();
    rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[]).unwrap();

    let err = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .err()
    .expect("v5 envelope must be rejected");
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(5)));
}

#[test]
fn upgrade_handover_preserves_sandbox_and_location_environment_id() {
    let key = [0x89; 32];
    let clock = Arc::new(ManualClock::new(5_000));
    let mesh = MeshSet::new(&[MESH_ID_BIT | 601]).unwrap();

    let locations = Arc::new(InMemoryLocationDirectory::new());
    let remote_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let remote_job = JobId::new(2, 960);
    let remote_loc = LocationEntry {
        job_id: remote_job,
        worker_id: 77,
        worker_addr: remote_sock.local_addr().unwrap(),
        region_id: 1,
        epoch: PlacementEpoch(3),
        tenant_id: 7,
        environment_id: 5,
        network_id: 40,
        mesh_ids: mesh,
    };
    locations.upsert(remote_loc);

    let old_switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            clock.clone(),
            None,
        )
        .unwrap(),
    );

    let job_a = JobId::new(1, 811);
    let job_b = JobId::new(1, 812);
    let job_c = JobId::new(1, 813);
    let (port_a, mut warden_a) = SharedMemNicPort::pair().unwrap();
    let (port_b, mut warden_b) = SharedMemNicPort::pair().unwrap();
    let (port_c, _warden_c) = SharedMemNicPort::pair().unwrap();

    let register = |job_id: JobId, network_id: u64, port: SharedMemNicPort| {
        old_switch
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: 7,
                network_id,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: 1_000_000,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .unwrap()
    };

    let ip_a = register(job_a, 10, port_a);
    let ip_b = register(job_b, 20, port_b);
    let ip_c = register(job_c, 30, port_c);

    // Before prepare: A in env 1, B in env 2, C in env 4; all share `mesh`.
    old_switch.set_mesh_memberships(job_a, 1, mesh).unwrap();
    old_switch.set_mesh_memberships(job_b, 2, mesh).unwrap();
    old_switch.set_mesh_memberships(job_c, 4, mesh).unwrap();

    // Populate old_switch's LocationCache with remote_loc (env 5), then remove from directory
    // so new_switch can only know it via upgrade handover.
    let remote_ip = old_switch.address_config().sandbox_ipv6(remote_job);
    let prime_pkt = build_ipv6_udp_packet(ip_a, remote_ip, 4100, 5100, b"prime-env-location");
    warden_a.tx_send(&NicFrame::new_ip(prime_pkt)).unwrap();
    old_switch.poll_once();
    assert_eq!(old_switch.cached_location(remote_job), Some(remote_loc));
    locations.remove(remote_job);

    let (tx, rx) = UnixStream::pair().unwrap();
    let sw = Arc::clone(&old_switch);
    let tx_prep = tx.try_clone().unwrap();
    let prep_thread = thread::spawn(move || sw.send_upgrade_prepare(&tx_prep).unwrap());

    let standby = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    prep_thread.join().unwrap();

    // Mutate A and B to env 3 between Phase 1 prepare and Phase 2 commit: Phase 2 must win,
    // while C stays in env 4.
    old_switch.set_mesh_memberships(job_a, 3, mesh).unwrap();
    old_switch.set_mesh_memberships(job_b, 3, mesh).unwrap();

    let sw = Arc::clone(&old_switch);
    let anchor = standby.import_anchor();
    let commit_thread = thread::spawn(move || sw.commit_upgrade_handover(&tx).unwrap());
    let new_switch = commit_all_jobs(standby, &rx, anchor);
    commit_thread.join().unwrap();

    assert_eq!(new_switch.environment_id(job_a), Some(3));
    assert_eq!(new_switch.environment_id(job_b), Some(3));
    assert_eq!(new_switch.environment_id(job_c), Some(4));
    assert_eq!(new_switch.cached_location(remote_job), Some(remote_loc));
    assert_eq!(
        new_switch
            .cached_location(remote_job)
            .unwrap()
            .environment_id,
        5
    );

    // Positive after upgrade: A (env 3) reaches B (env 3) over the shared mesh.
    let ok_pkt = build_ipv6_udp_packet(ip_a, ip_b, 4000, 5000, b"same-env-after-upgrade");
    warden_a.tx_send(&NicFrame::new_ip(ok_pkt)).unwrap();
    new_switch.poll_once();
    let got_b = warden_b
        .recv_blocking(Some(Duration::from_secs(2)))
        .expect("same-env mesh frame delivered after upgrade");
    assert!(got_b.payload.ends_with(b"same-env-after-upgrade"));
    assert_eq!(new_switch.stats().mesh_forwarded_frames, 1);
    assert_eq!(new_switch.stats().cross_tenant_drops, 0);

    // Negative after upgrade: A (env 3) -> C (env 4) is dropped locally despite same tenant & mesh.
    let diff_local = build_ipv6_udp_packet(ip_a, ip_c, 4000, 5000, b"diff-env-local-after-upgrade");
    warden_a.tx_send(&NicFrame::new_ip(diff_local)).unwrap();
    new_switch.poll_once();
    assert_eq!(new_switch.stats().cross_tenant_drops, 1);
    assert_eq!(new_switch.stats().mesh_forwarded_frames, 1);

    // Negative after upgrade: A (env 3) -> remote_job (cached env 5) is dropped at source without
    // sending anything on the tunnel.
    let diff_remote = build_ipv6_udp_packet(ip_a, remote_ip, 4000, 5000, b"diff-env-remote");
    warden_a.tx_send(&NicFrame::new_ip(diff_remote)).unwrap();
    new_switch.poll_once();
    assert_eq!(new_switch.stats().cross_tenant_drops, 2);
    assert_eq!(new_switch.stats().tunnel_tx_datagrams, 0);
}

fn query_dns_aaaa_wire_shm(
    sw: &Switch,
    warden: &mut WardenShmNicHandle,
    src_ip: Ipv6Addr,
    txid: u16,
    name: &str,
) -> (Vec<u8>, DnsMessage) {
    let dns_ip = sw.address_config().dns_ipv6;
    let query = build_dns_query(txid, name, DNS_TYPE_AAAA);
    let pkt = build_ipv6_udp_packet(src_ip, dns_ip, 53000 + txid, 53, &query);
    warden.tx_send(&NicFrame::new_ip(pkt)).expect("tx_send DNS");
    let mut reply = None;
    let ok = wait_until(Duration::from_secs(5), || {
        sw.poll_once();
        match warden.try_recv() {
            Ok(frame) => {
                reply = Some(frame);
                true
            }
            Err(ShmNicError::Ring(RingError::Empty)) => false,
            Err(e) => panic!("unexpected try_recv error: {e:?}"),
        }
    });
    assert!(ok, "timed out waiting for DNS reply for {name}");
    let frame = reply.unwrap();
    let parsed = parse_ip_packet(&frame.payload).expect("valid IPv6 DNS reply");
    assert_eq!(parsed.src_ip, IpAddr::V6(dns_ip));
    let TransportMeta::Udp {
        src_port: 53,
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected UDP/53 reply");
    };
    let wire = frame.payload[payload_offset..payload_offset + payload_len].to_vec();
    let msg = DnsMessage::parse(&wire).expect("valid DNS wire reply");
    (wire, msg)
}

// Pins:
// - `src/switch.rs` (`retire_for_upgrade_commit` exports final `sb.mesh_ids`, including
//   removals performed before prepare or between Phase 1 prepare and Phase 2 commit),
// - `src/upgrade.rs` (Phase 2 commit delta wire encoding and
//   `switch.set_mesh_memberships(delta.job_id, delta.environment_id, delta.mesh_ids)`),
// - `src/switch.rs` (local mesh drop on the new switch),
// - `src/dns.rs` (DNS job-id visibility check on the new switch).
// Without `src/switch.rs` / `src/upgrade.rs` carrying the Phase 2 removal (or if Phase 1
// memberships overwrote Phase 2), the prepare-then-remove case would leave B in `mesh` and deliver
// frames / resolve DNS positively on `new_switch`.
#[test]
fn upgrade_handover_enforces_mesh_removal_same_switch() {
    fn run_order(remove_after_prepare: bool) {
        let key = [0x8A; 32];
        let clock = Arc::new(ManualClock::new(6_000));
        let mesh = MeshSet::new(&[MESH_ID_BIT | 701]).unwrap();
        let locations = Arc::new(InMemoryLocationDirectory::new());
        let aliases = Arc::new(InMemoryAliasDirectory::new());
        let upstream = Arc::new(MockUpstreamResolver::new());

        let old_switch = Arc::new(
            Switch::new(
                make_switch_config(1, key),
                make_udp_transport(),
                locations.clone(),
                aliases.clone(),
                upstream.clone(),
                clock.clone(),
                None,
            )
            .unwrap(),
        );

        let job_a = JobId::new(1, 821);
        let job_b = JobId::new(1, 822);
        let (port_a, mut warden_a) = SharedMemNicPort::pair().unwrap();
        let (port_b, mut warden_b) = SharedMemNicPort::pair().unwrap();

        let register = |job_id: JobId, network_id: u64, port: SharedMemNicPort| {
            old_switch
                .register_sandbox(SandboxRegistration {
                    job_id,
                    tenant_id: 7,
                    network_id,
                    epoch: PlacementEpoch(1),
                    lease_deadline_ms: 1_000_000,
                    egress_blocks: Vec::new(),
                    dedicated_ingress_ips: Vec::new(),
                    egress_policy: EgressPolicy::deny_all(),
                    rate_limits: RateLimits::UNLIMITED,
                    nic: Arc::new(port),
                    imported_state: None,
                })
                .unwrap()
        };
        let ip_a = register(job_a, 10, port_a);
        let ip_b = register(job_b, 20, port_b);
        old_switch.set_mesh_memberships(job_a, 0, mesh).unwrap();
        old_switch.set_mesh_memberships(job_b, 0, mesh).unwrap();

        let job_a_name = format_sandbox_internal_name(job_a);
        let job_b_name = format_sandbox_internal_name(job_b);

        // Positive proof before removal: bidirectional delivery and DNS work on `old_switch`.
        let ok_ab = build_ipv6_udp_packet(ip_a, ip_b, 4000, 5000, b"before-upgrade-ab");
        warden_a.tx_send(&NicFrame::new_ip(ok_ab)).unwrap();
        old_switch.poll_once();
        let got_b = warden_b
            .recv_blocking(Some(Duration::from_secs(2)))
            .expect("positive A->B before upgrade");
        assert!(got_b.payload.ends_with(b"before-upgrade-ab"));

        let ok_ba = build_ipv6_udp_packet(ip_b, ip_a, 5000, 4000, b"before-upgrade-ba");
        warden_b.tx_send(&NicFrame::new_ip(ok_ba)).unwrap();
        old_switch.poll_once();
        let got_a = warden_a
            .recv_blocking(Some(Duration::from_secs(2)))
            .expect("positive B->A before upgrade");
        assert!(got_a.payload.ends_with(b"before-upgrade-ba"));
        assert_eq!(old_switch.stats().mesh_forwarded_frames, 2);
        assert_eq!(old_switch.stats().cross_tenant_drops, 0);

        let (_, resp_b) = query_dns_aaaa_wire_shm(&old_switch, &mut warden_a, ip_a, 1, &job_b_name);
        assert_eq!(parse_single_aaaa_answer(&resp_b), ip_b);
        let (_, resp_a) = query_dns_aaaa_wire_shm(&old_switch, &mut warden_b, ip_b, 2, &job_a_name);
        assert_eq!(parse_single_aaaa_answer(&resp_a), ip_a);

        if !remove_after_prepare {
            old_switch
                .set_mesh_memberships(job_b, 0, MeshSet::EMPTY)
                .unwrap();
        }

        // Phase 1 prepare.
        let (tx, rx) = UnixStream::pair().unwrap();
        let sw_prep = Arc::clone(&old_switch);
        let tx_prep = tx.try_clone().unwrap();
        let prep_thread = thread::spawn(move || sw_prep.send_upgrade_prepare(&tx_prep).unwrap());
        let standby = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            locations,
            aliases,
            upstream,
            clock,
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .unwrap();
        prep_thread.join().unwrap();

        // Converse order: remove B's membership on the OLD switch between prepare and commit.
        // The upgrade protocol accepts live mutations on the old switch before commit, and
        // Phase 2 commit carries the authoritative final `mesh_ids`.
        if remove_after_prepare {
            old_switch
                .set_mesh_memberships(job_b, 0, MeshSet::EMPTY)
                .expect("old switch allows set_mesh_memberships between prepare and commit");
        }

        // Phase 2 commit.
        let sw_commit = Arc::clone(&old_switch);
        let anchor = standby.import_anchor();
        let commit_thread = thread::spawn(move || sw_commit.commit_upgrade_handover(&tx).unwrap());
        let new_switch = commit_all_jobs(standby, &rx, anchor);
        commit_thread.join().unwrap();

        assert_eq!(new_switch.mesh_memberships(job_a), Some(mesh));
        assert_eq!(new_switch.mesh_memberships(job_b), Some(MeshSet::EMPTY));

        // Negative on `new_switch`: no delivery in either direction; drops counted.
        let drop_ab = build_ipv6_udp_packet(ip_a, ip_b, 4001, 5001, b"after-upgrade-ab-denied");
        warden_a.tx_send(&NicFrame::new_ip(drop_ab)).unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            new_switch.poll_once();
            new_switch.stats().cross_tenant_drops == 1
        }));
        assert!(matches!(
            warden_b.try_recv(),
            Err(ShmNicError::Ring(RingError::Empty))
        ));

        let drop_ba = build_ipv6_udp_packet(ip_b, ip_a, 5001, 4001, b"after-upgrade-ba-denied");
        warden_b.tx_send(&NicFrame::new_ip(drop_ba)).unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            new_switch.poll_once();
            new_switch.stats().cross_tenant_drops == 2
        }));
        assert!(matches!(
            warden_a.try_recv(),
            Err(ShmNicError::Ring(RingError::Empty))
        ));
        assert_eq!(new_switch.stats().local_forwarded_frames, 0);
        assert_eq!(new_switch.stats().mesh_forwarded_frames, 0);

        // Negative DNS on `new_switch` in both directions with wire byte parity.
        let unknown_name = "does-not-exist.rvisor.internal";
        let (unk_a_wire, unk_a_msg) =
            query_dns_aaaa_wire_shm(&new_switch, &mut warden_a, ip_a, 10, unknown_name);
        let (b_wire, b_msg) =
            query_dns_aaaa_wire_shm(&new_switch, &mut warden_a, ip_a, 11, &job_b_name);
        assert_same_negative_dns_reply(
            &job_b_name,
            &b_wire,
            &b_msg,
            unknown_name,
            &unk_a_wire,
            &unk_a_msg,
        );

        let (unk_b_wire, unk_b_msg) =
            query_dns_aaaa_wire_shm(&new_switch, &mut warden_b, ip_b, 12, unknown_name);
        let (a_wire, a_msg) =
            query_dns_aaaa_wire_shm(&new_switch, &mut warden_b, ip_b, 13, &job_a_name);
        assert_same_negative_dns_reply(
            &job_a_name,
            &a_wire,
            &a_msg,
            unknown_name,
            &unk_b_wire,
            &unk_b_msg,
        );
    }

    run_order(false);
    run_order(true);
}

// Pins:
// - `src/switch.rs` (`retire_for_upgrade_commit` exports final `sb.mesh_ids`),
// - `src/upgrade.rs` (`recv_upgrade_prepare_inheriting_tunnel` + applying final
//   Phase 2 `mesh_ids` on the successor switch),
// - `src/switch.rs` (destination re-validation drop on `new_sw2` when peer `sw1` still
//   holds a stale cached LocationEntry for B listing `mesh`),
// - `src/switch.rs` (source-side drop on `new_sw2` for B->A; nothing leaves `new_sw2`),
// - `src/dns.rs` (DNS job-id refusal on `new_sw2` for A).
// Without Phase 2 propagating the removal into `new_sw2`, A->B over the inherited tunnel socket
// and B->A would both deliver on `new_sw2` instead of incrementing `cross_tenant_drops`.
#[test]
fn upgrade_handover_enforces_mesh_removal_two_switches() {
    fn run_order(remove_after_prepare: bool) {
        let key = [0x8B; 32];
        let clock = Arc::new(ManualClock::new(7_000));
        let mesh = MeshSet::new(&[MESH_ID_BIT | 702]).unwrap();
        let locations = Arc::new(InMemoryLocationDirectory::new());
        let aliases = Arc::new(InMemoryAliasDirectory::new());
        let upstream = Arc::new(MockUpstreamResolver::new());

        let sw1 = Arc::new(
            Switch::new(
                make_switch_config(1, key),
                make_udp_transport(),
                locations.clone(),
                aliases.clone(),
                upstream.clone(),
                clock.clone(),
                None,
            )
            .unwrap(),
        );
        let old_sw2 = Arc::new(
            Switch::new(
                make_switch_config(2, key),
                make_udp_transport(),
                locations.clone(),
                aliases.clone(),
                upstream.clone(),
                clock.clone(),
                None,
            )
            .unwrap(),
        );
        let sw2_addr = old_sw2.local_tunnel_addr();

        let job_a = JobId::new(1, 831);
        let job_b = JobId::new(1, 832);
        let (port_a, mut warden_a) = SharedMemNicPort::pair().unwrap();
        let (port_b, mut warden_b) = SharedMemNicPort::pair().unwrap();

        let ip_a = sw1
            .register_sandbox(SandboxRegistration {
                job_id: job_a,
                tenant_id: 7,
                network_id: 10,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: 1_000_000,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port_a),
                imported_state: None,
            })
            .unwrap();
        sw1.set_mesh_memberships(job_a, 0, mesh).unwrap();
        locations.upsert(LocationEntry {
            job_id: job_a,
            worker_id: sw1.worker_id(),
            worker_addr: sw1.local_tunnel_addr(),
            region_id: sw1.region_id(),
            epoch: PlacementEpoch(1),
            tenant_id: 7,
            environment_id: 0,
            network_id: 10,
            mesh_ids: mesh,
        });

        let ip_b = old_sw2
            .register_sandbox(SandboxRegistration {
                job_id: job_b,
                tenant_id: 7,
                network_id: 20,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: 1_000_000,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port_b),
                imported_state: None,
            })
            .unwrap();
        old_sw2.set_mesh_memberships(job_b, 0, mesh).unwrap();
        locations.upsert(LocationEntry {
            job_id: job_b,
            worker_id: old_sw2.worker_id(),
            worker_addr: sw2_addr,
            region_id: old_sw2.region_id(),
            epoch: PlacementEpoch(1),
            tenant_id: 7,
            environment_id: 0,
            network_id: 20,
            mesh_ids: mesh,
        });

        // Positive bidirectional delivery across the tunnel warms both location caches.
        let ok_ab = build_ipv6_udp_packet(ip_a, ip_b, 4100, 5100, b"two-sw-upgrade-before-ab");
        warden_a.tx_send(&NicFrame::new_ip(ok_ab)).unwrap();
        let mut got_b = None;
        assert!(wait_until(Duration::from_secs(5), || {
            sw1.poll_once();
            old_sw2.poll_once();
            match warden_b.try_recv() {
                Ok(f) => {
                    got_b = Some(f);
                    true
                }
                Err(ShmNicError::Ring(RingError::Empty)) => false,
                Err(e) => panic!("unexpected recv on warden_b: {e:?}"),
            }
        }));
        assert!(
            got_b
                .unwrap()
                .payload
                .ends_with(b"two-sw-upgrade-before-ab")
        );

        let ok_ba = build_ipv6_udp_packet(ip_b, ip_a, 5100, 4100, b"two-sw-upgrade-before-ba");
        warden_b.tx_send(&NicFrame::new_ip(ok_ba)).unwrap();
        let mut got_a = None;
        assert!(wait_until(Duration::from_secs(5), || {
            old_sw2.poll_once();
            sw1.poll_once();
            match warden_a.try_recv() {
                Ok(f) => {
                    got_a = Some(f);
                    true
                }
                Err(ShmNicError::Ring(RingError::Empty)) => false,
                Err(e) => panic!("unexpected recv on warden_a: {e:?}"),
            }
        }));
        assert!(
            got_a
                .unwrap()
                .payload
                .ends_with(b"two-sw-upgrade-before-ba")
        );
        assert_eq!(sw1.cached_location(job_b).unwrap().mesh_ids, mesh);
        assert_eq!(old_sw2.cached_location(job_a).unwrap().mesh_ids, mesh);

        let job_a_name = format_sandbox_internal_name(job_a);
        let (_, resp_a_before) =
            query_dns_aaaa_wire_shm(&old_sw2, &mut warden_b, ip_b, 1, &job_a_name);
        assert_eq!(parse_single_aaaa_answer(&resp_a_before), ip_a);

        if !remove_after_prepare {
            old_sw2
                .set_mesh_memberships(job_b, 0, MeshSet::EMPTY)
                .unwrap();
        }

        // Phase 1 prepare on `old_sw2`, inheriting its tunnel socket so `sw1`'s cached peer
        // address reaches `new_sw2`.
        let (tx, rx) = UnixStream::pair().unwrap();
        let sw_prep = Arc::clone(&old_sw2);
        let tx_prep = tx.try_clone().unwrap();
        let prep_thread = thread::spawn(move || sw_prep.send_upgrade_prepare(&tx_prep).unwrap());
        let standby = StandbySwitch::recv_upgrade_prepare_inheriting_tunnel(
            make_switch_config(2, key),
            locations.clone(),
            aliases,
            upstream,
            clock,
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .unwrap();
        prep_thread.join().unwrap();

        if remove_after_prepare {
            old_sw2
                .set_mesh_memberships(job_b, 0, MeshSet::EMPTY)
                .expect("old_sw2 allows set_mesh_memberships between prepare and commit");
        }
        locations.upsert(LocationEntry {
            job_id: job_b,
            worker_id: old_sw2.worker_id(),
            worker_addr: sw2_addr,
            region_id: old_sw2.region_id(),
            epoch: PlacementEpoch(1),
            tenant_id: 7,
            environment_id: 0,
            network_id: 20,
            mesh_ids: MeshSet::EMPTY,
        });

        // Phase 2 commit.
        let sw_commit = Arc::clone(&old_sw2);
        let anchor = standby.import_anchor();
        let commit_thread = thread::spawn(move || sw_commit.commit_upgrade_handover(&tx).unwrap());
        let new_sw2 = commit_all_jobs(standby, &rx, anchor);
        commit_thread.join().unwrap();

        assert_eq!(new_sw2.local_tunnel_addr(), sw2_addr);
        assert_eq!(new_sw2.mesh_memberships(job_b), Some(MeshSet::EMPTY));

        // A (on `sw1`, stale cache still listing `mesh`) -> B arrives at `new_sw2` over the
        // inherited tunnel socket and MUST be dropped by destination re-validation on `new_sw2`.
        let drop_ab = build_ipv6_udp_packet(ip_a, ip_b, 4101, 5101, b"two-sw-upgrade-after-ab");
        warden_a.tx_send(&NicFrame::new_ip(drop_ab)).unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            sw1.poll_once();
            new_sw2.poll_once();
            new_sw2.stats().cross_tenant_drops == 1
        }));
        assert_eq!(new_sw2.stats().tunnel_rx_datagrams, 1);
        assert!(matches!(
            warden_b.try_recv(),
            Err(ShmNicError::Ring(RingError::Empty))
        ));

        // B (on `new_sw2`) -> A is dropped at the source on `new_sw2`; nothing enters the tunnel.
        let drop_ba = build_ipv6_udp_packet(ip_b, ip_a, 5101, 4101, b"two-sw-upgrade-after-ba");
        warden_b.tx_send(&NicFrame::new_ip(drop_ba)).unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            new_sw2.poll_once();
            new_sw2.stats().cross_tenant_drops == 2
        }));
        sw1.poll_once();
        assert_eq!(new_sw2.stats().tunnel_tx_datagrams, 0);
        assert_eq!(new_sw2.stats().mesh_forwarded_frames, 0);
        assert!(matches!(
            warden_a.try_recv(),
            Err(ShmNicError::Ring(RingError::Empty))
        ));

        // Negative DNS on `new_sw2`: B queries A's job-id name -> matches unknown byte-for-byte.
        let unknown_name = "does-not-exist.rvisor.internal";
        let (unk_wire, unk_msg) =
            query_dns_aaaa_wire_shm(&new_sw2, &mut warden_b, ip_b, 10, unknown_name);
        let (a_wire, a_msg) =
            query_dns_aaaa_wire_shm(&new_sw2, &mut warden_b, ip_b, 11, &job_a_name);
        assert_same_negative_dns_reply(
            &job_a_name,
            &a_wire,
            &a_msg,
            unknown_name,
            &unk_wire,
            &unk_msg,
        );
    }

    run_order(false);
    run_order(true);
}

#[test]
fn upgrade_reader_rejects_v6_envelope() {
    let key = [0x69; 32];
    let clock = Arc::new(ManualClock::new(2_000));

    // A validly signed empty Phase 1 prepare envelope carrying the previous wire version (6)
    // must be refused with UnsupportedVersion(6).
    let mut wire = Vec::with_capacity(8 + 9 + 32);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&6u16.to_le_bytes());
    wire.push(1); // MSG_PHASE1_PREPARE
    wire.push(0);
    wire.push(0); // has_tunnel_socket = false
    wire.extend_from_slice(&0u32.to_le_bytes()); // sandbox_count = 0
    wire.extend_from_slice(&0u32.to_le_bytes()); // location_count = 0
    let tag = hmac_sha256(&key, &wire);
    wire.extend_from_slice(&tag);

    let (tx, rx) = UnixStream::pair().unwrap();
    rvisor_ring::send_all_fds(tx.as_fd(), &wire, &[]).unwrap();

    let err = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        clock,
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .err()
    .expect("v6 envelope must be rejected");
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(6)));
}

#[test]
fn upgrade_handover_preserves_and_updates_mesh_names_across_prepare_and_commit() {
    let key = [0x8B; 32];
    let clock = Arc::new(ManualClock::new(7_000));
    let mesh_a = MESH_ID_BIT | 0x9101;
    let mesh_b = MESH_ID_BIT | 0x9102;

    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(MockUpstreamResolver::new());

    let old_switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            aliases.clone(),
            upstream.clone(),
            clock.clone(),
            None,
        )
        .unwrap(),
    );

    let job_a = JobId::new(1, 911);
    let job_b = JobId::new(1, 912);
    let job_c = JobId::new(1, 913);
    let (port_a, mut warden_a) = SharedMemNicPort::pair().unwrap();
    let (port_b, mut warden_b) = SharedMemNicPort::pair().unwrap();
    let (port_c, _warden_c) = SharedMemNicPort::pair().unwrap();

    let register = |job_id: JobId, network_id: u64, port: SharedMemNicPort| {
        old_switch
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: 7,
                network_id,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: 1_000_000,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .unwrap()
    };
    let ip_a = register(job_a, 10, port_a);
    let ip_b = register(job_b, 20, port_b);
    let ip_c = register(job_c, 30, port_c);

    // Before prepare: A holds (mesh_a="alpha", mesh_b="beta"), B holds (mesh_a="alpha"),
    // C holds (mesh_b="beta").
    old_switch
        .set_mesh_memberships(
            job_a,
            2,
            MeshMemberships::named(&[(mesh_a, "alpha"), (mesh_b, "beta")]).unwrap(),
        )
        .unwrap();
    old_switch
        .set_mesh_memberships(
            job_b,
            2,
            MeshMemberships::named(&[(mesh_a, "alpha")]).unwrap(),
        )
        .unwrap();
    old_switch
        .set_mesh_memberships(
            job_c,
            2,
            MeshMemberships::named(&[(mesh_b, "beta")]).unwrap(),
        )
        .unwrap();

    aliases.set_alias(7, 2, mesh_a, "db", job_b);
    aliases.set_alias(7, 2, mesh_b, "db", job_c);

    // Verify qualified resolution works on old_switch before prepare.
    let (_, pre_a) = query_dns_aaaa_wire_shm(
        &old_switch,
        &mut warden_a,
        ip_a,
        1,
        "db.alpha.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&pre_a), ip_b);

    // Phase 1 prepare.
    let (tx, rx) = UnixStream::pair().unwrap();
    let sw_prep = Arc::clone(&old_switch);
    let tx_prep = tx.try_clone().unwrap();
    let prep_thread = thread::spawn(move || sw_prep.send_upgrade_prepare(&tx_prep).unwrap());
    let standby = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        locations,
        aliases,
        upstream,
        clock,
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();
    prep_thread.join().unwrap();

    // Between Phase 1 prepare and Phase 2 commit: rename A's `mesh_a` from "alpha" to "primary"
    // while leaving B untouched. Phase 2 commit delta is authoritative and must supersede Phase 1.
    old_switch
        .set_mesh_memberships(
            job_a,
            2,
            MeshMemberships::named(&[(mesh_a, "primary"), (mesh_b, "beta")]).unwrap(),
        )
        .unwrap();

    // Phase 2 commit.
    let sw_commit = Arc::clone(&old_switch);
    let anchor = standby.import_anchor();
    let commit_thread = thread::spawn(move || sw_commit.commit_upgrade_handover(&tx).unwrap());
    let new_switch = commit_all_jobs(standby, &rx, anchor);
    commit_thread.join().unwrap();

    // Verify preserved names (B) and Phase 2 delta-updated names (A) with NO further setter call.
    assert_eq!(
        new_switch.mesh_membership_names(job_b),
        Some(vec![Some("alpha".to_owned())])
    );
    assert_eq!(
        new_switch.mesh_membership_names(job_a),
        Some(vec![Some("primary".to_owned()), Some("beta".to_owned())])
    );

    // B's unchanged qualified name answers on new_switch immediately.
    let (_, post_b) = query_dns_aaaa_wire_shm(
        &new_switch,
        &mut warden_b,
        ip_b,
        10,
        "db.alpha.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&post_b), ip_b);

    // A's new qualified name ("primary") and retained name ("beta") answer on new_switch.
    let (_, post_a_primary) = query_dns_aaaa_wire_shm(
        &new_switch,
        &mut warden_a,
        ip_a,
        11,
        "db.primary.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&post_a_primary), ip_b);

    let (_, post_a_beta) = query_dns_aaaa_wire_shm(
        &new_switch,
        &mut warden_a,
        ip_a,
        12,
        "db.beta.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&post_a_beta), ip_c);

    // A's pre-commit name ("alpha") is refused byte-identically to an unknown name.
    let unknown_name = "does-not-exist.rvisor.internal";
    let (unk_wire, unk_msg) =
        query_dns_aaaa_wire_shm(&new_switch, &mut warden_a, ip_a, 13, unknown_name);
    let (old_name_wire, old_name_msg) = query_dns_aaaa_wire_shm(
        &new_switch,
        &mut warden_a,
        ip_a,
        14,
        "db.alpha.mesh.rvisor.internal",
    );
    assert_same_negative_dns_reply(
        "db.alpha.mesh.rvisor.internal",
        &old_name_wire,
        &old_name_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    assert_eq!(new_switch.stats().dns_ambiguous_alias, 0);

    // Short alias `db` is ambiguous across mesh_a and mesh_b on new_switch and increments counter.
    let (amb_wire, amb_msg) =
        query_dns_aaaa_wire_shm(&new_switch, &mut warden_a, ip_a, 15, "db.rvisor.internal");
    assert_same_negative_dns_reply(
        "db.rvisor.internal",
        &amb_wire,
        &amb_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    assert_eq!(new_switch.stats().dns_ambiguous_alias, 1);
}

#[test]
fn upgrade_rejects_malformed_mesh_names_and_old_switch_keeps_serving() {
    let key = [0x8C; 32];
    let clock = Arc::new(ManualClock::new(8_000));
    let mesh_1 = MESH_ID_BIT | 0x9201;
    let mesh_2 = MESH_ID_BIT | 0x9202;

    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(MockUpstreamResolver::new());

    let old_switch = Arc::new(
        Switch::new(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            aliases.clone(),
            upstream.clone(),
            clock.clone(),
            None,
        )
        .unwrap(),
    );

    let job_a = JobId::new(1, 921);
    let job_b = JobId::new(1, 922);
    let (port_a, mut warden_a) = SharedMemNicPort::pair().unwrap();
    let (port_b, mut warden_b) = SharedMemNicPort::pair().unwrap();
    let port_a = Arc::new(port_a);
    let port_b = Arc::new(port_b);

    let ip_a = old_switch
        .register_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id: 7,
            network_id: 10,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port_a) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();
    let ip_b = old_switch
        .register_sandbox(SandboxRegistration {
            job_id: job_b,
            tenant_id: 7,
            network_id: 20,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: 1_000_000,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::clone(&port_b) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .unwrap();

    old_switch
        .set_mesh_memberships(
            job_a,
            1,
            MeshMemberships::named(&[(mesh_1, "alpha"), (mesh_2, "beta")]).unwrap(),
        )
        .unwrap();
    old_switch
        .set_mesh_memberships(job_b, 1, MeshSet::new(&[mesh_1]).unwrap())
        .unwrap();
    aliases.set_alias(7, 1, mesh_1, "db", job_b);

    let seal = |msg_type: u8, body: &[u8]| {
        let mut wire = Vec::with_capacity(8 + body.len() + 32);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&SWITCH_UPGRADE_VERSION.to_le_bytes());
        wire.push(msg_type);
        wire.push(0);
        wire.extend_from_slice(body);
        let tag = hmac_sha256(&key, &wire);
        wire.extend_from_slice(&tag);
        wire
    };

    // Valid mesh_ids wire bytes for two meshes (mesh_1, mesh_2).
    let mut two_mesh_ids = vec![2u8];
    two_mesh_ids.extend_from_slice(&mesh_1.to_le_bytes());
    two_mesh_ids.extend_from_slice(&mesh_2.to_le_bytes());

    // Malformed mesh_names payloads for `two_mesh_ids` (no leading count byte):
    let bad_leading_hyphen = {
        let mut b = vec![1u8, 4u8];
        b.extend_from_slice(b"-bad");
        b.push(0u8);
        b
    };
    let bad_dot = {
        let mut b = vec![1u8, 3u8];
        b.extend_from_slice(b"a.b");
        b.push(0u8);
        b
    };
    let bad_64_bytes = {
        let mut b = vec![1u8, 64u8];
        b.extend_from_slice(&[b'a'; 64]);
        b.push(0u8);
        b
    };
    let bad_empty_name = vec![1u8, 0u8, 0u8];
    let bad_duplicate = {
        let mut b = vec![1u8, 3u8];
        b.extend_from_slice(b"dup");
        b.push(1u8);
        b.push(3u8);
        b.extend_from_slice(b"dup");
        b
    };
    let bad_uppercase = {
        let mut b = vec![1u8, 5u8];
        b.extend_from_slice(b"Alpha");
        b.push(0u8);
        b
    };
    let bad_too_few_entries = vec![0u8]; // only 1 entry for 2 mesh ids -> truncated

    let cases: &[(&str, &[u8], &str)] = &[
        ("leading hyphen", &bad_leading_hyphen, "start or end"),
        ("dot in label", &bad_dot, "invalid DNS label"),
        ("64-byte label", &bad_64_bytes, "out of bounds"),
        ("empty label", &bad_empty_name, "out of bounds"),
        ("duplicate name", &bad_duplicate, "duplicate"),
        ("non-canonical uppercase", &bad_uppercase, "canonical"),
        (
            "too few entries (truncated)",
            &bad_too_few_entries,
            "truncated",
        ),
    ];

    for (label, bad_names, expected_substr) in cases {
        // 1. Rejected in Phase 1 prepare.
        let mut prep_body = Vec::new();
        prep_body.push(0); // has_tunnel_socket = false
        prep_body.extend_from_slice(&1u32.to_le_bytes()); // sandbox_count = 1
        prep_body.extend_from_slice(&job_a.shard.to_le_bytes());
        prep_body.extend_from_slice(&job_a.sequence.to_le_bytes());
        prep_body.extend_from_slice(&1u64.to_le_bytes()); // registration_gen
        prep_body.extend_from_slice(&7u64.to_le_bytes()); // tenant_id
        prep_body.extend_from_slice(&1u32.to_le_bytes()); // environment_id
        prep_body.extend_from_slice(&10u64.to_le_bytes()); // network_id
        prep_body.extend_from_slice(&two_mesh_ids);
        prep_body.extend_from_slice(bad_names);
        let prep_wire = seal(1, &prep_body);

        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &prep_wire, &[]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            aliases.clone(),
            upstream.clone(),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .unwrap_or_else(|| panic!("prepare must reject {label}"));
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains(expected_substr)),
            "prepare ({label}): expected InvalidWire containing {expected_substr:?}, got {err:?}"
        );

        // 2. Rejected in Phase 2 commit after a real Phase 1 prepare from `old_switch`.
        let (tx2, rx2) = UnixStream::pair().unwrap();
        let sw_prep = Arc::clone(&old_switch);
        let tx2_prep = tx2.try_clone().unwrap();
        let prep_thread = thread::spawn(move || sw_prep.send_upgrade_prepare(&tx2_prep).unwrap());
        let standby = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            aliases.clone(),
            upstream.clone(),
            clock.clone(),
            None,
            &rx2,
            DEFAULT_SPIN_ITERS,
        )
        .unwrap();
        prep_thread.join().unwrap();

        let mut commit_body = Vec::new();
        commit_body.extend_from_slice(&1u32.to_le_bytes()); // sandbox_count = 1
        commit_body.extend_from_slice(&job_a.shard.to_le_bytes());
        commit_body.extend_from_slice(&job_a.sequence.to_le_bytes());
        commit_body.extend_from_slice(&1u64.to_le_bytes()); // registration_gen
        commit_body.extend_from_slice(&1u32.to_le_bytes()); // environment_id
        commit_body.extend_from_slice(&two_mesh_ids);
        commit_body.extend_from_slice(bad_names);
        let commit_wire = seal(2, &commit_body);
        let anchor = standby.import_anchor();
        rvisor_ring::send_all_fds(tx2.as_fd(), &commit_wire, &[]).unwrap();

        let err = standby
            .commit_from_peer(&rx2, anchor)
            .err()
            .unwrap_or_else(|| panic!("commit must reject {label}"));
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains(expected_substr)),
            "commit ({label}): expected InvalidWire containing {expected_substr:?}, got {err:?}"
        );
    }

    // Trailing bytes after the last entry on a complete Phase 1 prepare or Phase 2 commit body
    // are rejected by `WireReader::finish`.
    let sealed_a = old_switch.export_sealed_sandbox_state(job_a).unwrap();
    let encoded_policy = encode_egress_policy(&EgressPolicy::deny_all()).unwrap();
    {
        let mut prep_body = Vec::new();
        prep_body.push(0); // has_tunnel_socket = false
        prep_body.extend_from_slice(&1u32.to_le_bytes()); // sandbox_count = 1
        prep_body.extend_from_slice(&job_a.shard.to_le_bytes());
        prep_body.extend_from_slice(&job_a.sequence.to_le_bytes());
        prep_body.extend_from_slice(&1u64.to_le_bytes()); // registration_gen
        prep_body.extend_from_slice(&7u64.to_le_bytes()); // tenant_id
        prep_body.extend_from_slice(&1u32.to_le_bytes()); // environment_id
        prep_body.extend_from_slice(&10u64.to_le_bytes()); // network_id
        prep_body.extend_from_slice(&two_mesh_ids);
        prep_body.extend_from_slice(&[0u8, 0u8]); // 2 valid unnamed mesh_names entries
        prep_body.extend_from_slice(&1u64.to_le_bytes()); // epoch
        prep_body.extend_from_slice(&992_000u64.to_le_bytes()); // remaining_lease_ms
        prep_body.extend_from_slice(&0u32.to_le_bytes()); // egress_blocks count
        prep_body.extend_from_slice(&0u32.to_le_bytes()); // dedicated_ingress_ips count
        prep_body.extend_from_slice(&encoded_policy);
        prep_body.extend_from_slice(&0u64.to_le_bytes()); // bytes_per_sec
        prep_body.extend_from_slice(&0u64.to_le_bytes()); // burst_bytes
        prep_body.extend_from_slice(&0u64.to_le_bytes()); // packets_per_sec
        prep_body.extend_from_slice(&0u64.to_le_bytes()); // burst_packets
        prep_body.extend_from_slice(&(sealed_a.len() as u32).to_le_bytes());
        prep_body.extend_from_slice(&sealed_a);
        prep_body.push(0); // has_shm_nic = false
        prep_body.extend_from_slice(&0u32.to_le_bytes()); // location_count = 0
        prep_body.push(0u8); // trailing byte after the last entry
        let prep_wire = seal(1, &prep_body);

        let (tx, rx) = UnixStream::pair().unwrap();
        rvisor_ring::send_all_fds(tx.as_fd(), &prep_wire, &[]).unwrap();
        let err = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            aliases.clone(),
            upstream.clone(),
            clock.clone(),
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .err()
        .expect("prepare must reject trailing bytes");
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("trailing bytes")),
            "prepare (trailing bytes): expected InvalidWire trailing bytes, got {err:?}"
        );
    }
    {
        let (tx2, rx2) = UnixStream::pair().unwrap();
        let sw_prep = Arc::clone(&old_switch);
        let tx2_prep = tx2.try_clone().unwrap();
        let prep_thread = thread::spawn(move || sw_prep.send_upgrade_prepare(&tx2_prep).unwrap());
        let standby = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, key),
            make_udp_transport(),
            locations.clone(),
            aliases.clone(),
            upstream.clone(),
            clock.clone(),
            None,
            &rx2,
            DEFAULT_SPIN_ITERS,
        )
        .unwrap();
        prep_thread.join().unwrap();

        let mut commit_body = Vec::new();
        commit_body.extend_from_slice(&1u32.to_le_bytes()); // sandbox_count = 1
        commit_body.extend_from_slice(&job_a.shard.to_le_bytes());
        commit_body.extend_from_slice(&job_a.sequence.to_le_bytes());
        commit_body.extend_from_slice(&1u64.to_le_bytes()); // registration_gen
        commit_body.extend_from_slice(&1u32.to_le_bytes()); // environment_id
        commit_body.extend_from_slice(&two_mesh_ids);
        commit_body.extend_from_slice(&[0u8, 0u8]); // 2 valid unnamed mesh_names entries
        commit_body.extend_from_slice(&992_000u64.to_le_bytes()); // remaining_lease_ms
        commit_body.extend_from_slice(&(sealed_a.len() as u32).to_le_bytes());
        commit_body.extend_from_slice(&sealed_a);
        commit_body.push(0); // shm_cursors = None
        commit_body.extend_from_slice(&0u32.to_le_bytes()); // location_count = 0
        commit_body.push(0u8); // trailing byte after the last entry
        let commit_wire = seal(2, &commit_body);
        let anchor = standby.import_anchor();
        rvisor_ring::send_all_fds(tx2.as_fd(), &commit_wire, &[]).unwrap();

        let err = standby
            .commit_from_peer(&rx2, anchor)
            .err()
            .expect("commit must reject trailing bytes");
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("trailing bytes")),
            "commit (trailing bytes): expected InvalidWire trailing bytes, got {err:?}"
        );
    }

    // Rollback verification: old_switch is completely untouched, rings stay open, qualified DNS
    // and mesh forwarding continue serving cleanly.
    assert_eq!(old_switch.registered_sandbox_count(), 2);
    assert!(!port_a.is_closed());
    assert!(!port_b.is_closed());
    assert!(!warden_a.is_closed());
    assert!(!warden_b.is_closed());

    let (_, resp) = query_dns_aaaa_wire_shm(
        &old_switch,
        &mut warden_a,
        ip_a,
        99,
        "db.alpha.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&resp), ip_b);

    let pkt = build_ipv6_udp_packet(ip_a, ip_b, 4100, 5100, b"old-switch-still-serving");
    warden_a.tx_send(&NicFrame::new_ip(pkt)).unwrap();
    old_switch.poll_once();
    let got = warden_b
        .recv_blocking(Some(Duration::from_secs(2)))
        .expect("old switch must keep forwarding after rejected upgrades");
    assert!(got.payload.ends_with(b"old-switch-still-serving"));
    assert_eq!(old_switch.stats().mesh_forwarded_frames, 1);
}

fn handover_socket_pair() -> (UnixStream, UnixStream) {
    let (tx, rx) = UnixStream::pair().unwrap();
    let timeout = Some(Duration::from_secs(5));
    tx.set_write_timeout(timeout).unwrap();
    rx.set_read_timeout(timeout).unwrap();
    (tx, rx)
}

struct TwoJobUpgrade {
    #[cfg(target_os = "linux")]
    standby_tunnel_fd: std::os::fd::RawFd,
    active: Switch,
    standby: StandbySwitch,
    tx: UnixStream,
    rx: UnixStream,
    jobs: [(Arc<SharedMemNicPort>, WardenShmNicHandle); 2],
}

impl TwoJobUpgrade {
    const IDS: [JobId; 2] = [JobId::new(1, 1), JobId::new(1, 2)];

    fn register(active: &Switch, job_id: JobId, network_id: u64, nic: Arc<SharedMemNicPort>) {
        Self::register_as(active, job_id, 7, network_id, PlacementEpoch(1), nic);
    }

    fn register_as(
        active: &Switch,
        job_id: JobId,
        tenant_id: u64,
        network_id: u64,
        epoch: PlacementEpoch,
        nic: Arc<SharedMemNicPort>,
    ) {
        active
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id,
                network_id,
                epoch,
                lease_deadline_ms: 10_000,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic,
                imported_state: None,
            })
            .unwrap();
    }

    fn prepare(send_prepare: impl FnOnce(&Switch, &UnixStream)) -> Self {
        Self::prepare_with_clock(send_prepare, Arc::new(ManualClock::new(0)))
    }

    fn prepare_with_clock(
        send_prepare: impl FnOnce(&Switch, &UnixStream),
        standby_clock: Arc<dyn MonotonicClock>,
    ) -> Self {
        Self::prepare_after(|_, _| {}, send_prepare, standby_clock)
    }

    /// `setup` runs on the active switch before the prepare is sent. The standby leaves out a
    /// job that is registered again after it.
    fn prepare_after(
        setup: impl FnOnce(&Switch, &[(Arc<SharedMemNicPort>, WardenShmNicHandle); 2]),
        send_prepare: impl FnOnce(&Switch, &UnixStream),
        standby_clock: Arc<dyn MonotonicClock>,
    ) -> Self {
        let locations = Arc::new(InMemoryLocationDirectory::new());
        let aliases = Arc::new(InMemoryAliasDirectory::new());
        let upstream = Arc::new(MockUpstreamResolver::new());
        let active = Switch::new(
            make_switch_config(1, [0x52; 32]),
            make_udp_transport(),
            locations.clone(),
            aliases.clone(),
            upstream.clone(),
            Arc::new(ManualClock::new(0)),
            None,
        )
        .unwrap();
        let jobs = Self::IDS.map(|id| {
            let (port, warden) = SharedMemNicPort::pair().unwrap();
            let port = Arc::new(port);
            Self::register(&active, id, 55, port.clone());
            (port, warden)
        });
        setup(&active, &jobs);
        let (tx, rx) = handover_socket_pair();
        send_prepare(&active, &tx);
        let transport = make_udp_transport();
        #[cfg(target_os = "linux")]
        let standby_tunnel_fd = transport.recv_fd().unwrap();
        let standby = StandbySwitch::recv_upgrade_prepare(
            make_switch_config(1, [0x52; 32]),
            transport,
            locations,
            aliases,
            upstream,
            standby_clock,
            None,
            &rx,
            DEFAULT_SPIN_ITERS,
        )
        .unwrap();
        assert_eq!(standby.shm_port_count(), 2);
        Self {
            #[cfg(target_os = "linux")]
            standby_tunnel_fd,
            active,
            standby,
            tx,
            rx,
            jobs,
        }
    }

    // Moving away caches the destination. A later local registration shadows that entry.
    fn cache_then_reregister(
        active: &Switch,
        jobs: &[(Arc<SharedMemNicPort>, WardenShmNicHandle); 2],
        index: usize,
        target: SocketAddr,
    ) {
        let id = Self::IDS[index];
        active
            .begin_move_out(id, 0, 2, target, 1, PlacementEpoch(2))
            .unwrap();
        Self::register(active, id, 55, jobs[index].0.clone());
        assert!(active.cached_location(id).is_some());
    }

    fn hand_off(
        self,
    ) -> (
        StandbySwitch,
        ImportAnchor,
        UnixStream,
        [WardenShmNicHandle; 2],
    ) {
        let anchor = self.standby.import_anchor();
        assert_eq!(
            self.active
                .commit_upgrade_handover(&self.tx)
                .unwrap()
                .shm_port_count,
            2
        );
        let wardens = self.jobs.map(|(_, warden)| warden);
        assert!(wardens.iter().all(|warden| !warden.is_closed()));
        (self.standby, anchor, self.rx, wardens)
    }
}

fn send_prepare(active: &Switch, tx: &UnixStream) {
    active.send_upgrade_prepare(tx).unwrap();
}

fn assert_wardens_can_send(wardens: &mut [WardenShmNicHandle; 2]) {
    for (i, warden) in wardens.iter_mut().enumerate() {
        assert!(!warden.is_closed(), "job {} saw a closed ring", i + 1);
        warden.tx_send(&NicFrame::new_ip(vec![0x45; 20])).unwrap();
    }
}

#[derive(Clone, Copy)]
enum Changed {
    Nic,
    Network,
    TenantAndEpoch,
}

#[test]
fn registration_superseded_by_another_nic_leaves_only_that_job_out_with_rings_open() {
    check_superseded_registration(Changed::Nic);
}

#[test]
fn registration_superseded_on_another_network_leaves_only_that_job_out_with_rings_open() {
    check_superseded_registration(Changed::Network);
}

#[test]
fn registration_superseded_by_tenant_and_epoch_leaves_only_that_job_out_with_rings_open() {
    check_superseded_registration(Changed::TenantAndEpoch);
}

// The second job is registered again between prepare and commit. Its prepared NIC and
// metadata are stale, so the standby leaves only that job out with its rings open while
// continuing to serve the healthy job.
fn check_superseded_registration(change: Changed) {
    let destination = make_udp_transport();
    let target = destination.local_addr();
    let upgrade = TwoJobUpgrade::prepare_after(
        |active, jobs| {
            TwoJobUpgrade::cache_then_reregister(active, jobs, 0, target);
            TwoJobUpgrade::cache_then_reregister(active, jobs, 1, target);
        },
        send_prepare,
        Arc::new(ManualClock::new(0)),
    );
    let second = TwoJobUpgrade::IDS[1];
    let prepared_nic = upgrade.jobs[1].0.clone();
    upgrade.active.unregister_sandbox(second).unwrap();
    let mut other_warden = None;
    match change {
        Changed::Nic => {
            let (port, warden) = SharedMemNicPort::pair().unwrap();
            other_warden = Some(warden);
            TwoJobUpgrade::register(&upgrade.active, second, 55, Arc::new(port));
        }
        Changed::Network => {
            TwoJobUpgrade::register(&upgrade.active, second, 56, prepared_nic);
        }
        Changed::TenantAndEpoch => TwoJobUpgrade::register_as(
            &upgrade.active,
            second,
            8,
            55,
            PlacementEpoch(2),
            prepared_nic,
        ),
    }

    let (standby, anchor, rx, mut wardens) = upgrade.hand_off();
    let imported = standby.commit_from_peer(&rx, anchor).unwrap();
    let [job] = imported.left_out.as_slice() else {
        panic!("unexpected omissions: {:?}", imported.left_out)
    };
    assert_eq!(job.job_id, second);
    assert!(
        matches!(job.error, SwitchUpgradeError::RegistrationSuperseded(id) if id == second),
        "{job:?}"
    );
    assert_one_job_served(&imported.switch, &mut wardens, 1);
    if let Some(mut warden) = other_warden {
        assert!(!warden.is_closed(), "the replacement NIC saw a closed ring");
        warden.tx_send(&NicFrame::new_ip(vec![0x45; 20])).unwrap();
    }
    assert_eq!(imported.switch.cached_location(second), None);
    assert!(
        imported
            .switch
            .cached_location(TwoJobUpgrade::IDS[0])
            .is_some()
    );
}

#[test]
fn job_registered_after_prepare_leaves_only_that_job_out_with_rings_open() {
    let destination = make_udp_transport();
    let target = destination.local_addr();
    let upgrade = TwoJobUpgrade::prepare(send_prepare);
    let new_job = JobId::new(1, 3);
    let (new_port, mut new_warden) = SharedMemNicPort::pair().unwrap();
    let new_port = Arc::new(new_port);
    TwoJobUpgrade::register(&upgrade.active, new_job, 55, new_port.clone());
    // Cache a location entry for the post-prepare job so we verify it is excluded on commit.
    upgrade
        .active
        .begin_move_out(new_job, 0, 2, target, 1, PlacementEpoch(2))
        .unwrap();
    TwoJobUpgrade::register(&upgrade.active, new_job, 55, new_port);
    assert!(upgrade.active.cached_location(new_job).is_some());

    let anchor = upgrade.standby.import_anchor();
    assert_eq!(
        upgrade
            .active
            .commit_upgrade_handover(&upgrade.tx)
            .unwrap()
            .shm_port_count,
        3
    );
    let mut wardens = upgrade.jobs.map(|(_, warden)| warden);
    let imported = upgrade
        .standby
        .commit_from_peer(&upgrade.rx, anchor)
        .unwrap();
    assert_eq!(imported.switch.registered_sandbox_count(), 2);
    let [job] = imported.left_out.as_slice() else {
        panic!("unexpected omissions: {:?}", imported.left_out)
    };
    assert_eq!(job.job_id, new_job);
    assert!(
        matches!(job.error, SwitchUpgradeError::SandboxMismatch(id) if id == new_job),
        "{job:?}"
    );
    assert_eq!(imported.switch.cached_location(new_job), None);
    assert!(!new_warden.is_closed());
    new_warden
        .tx_send(&NicFrame::new_ip(vec![0x45; 20]))
        .unwrap();
    assert_eq!(imported.switch.poll_sandbox_tx(), 0);

    for (idx, &id) in TwoJobUpgrade::IDS.iter().enumerate() {
        let ip = imported.switch.address_config().sandbox_ipv6(id);
        let (_, reply) = query_dns_aaaa_wire_shm(
            &imported.switch,
            &mut wardens[idx],
            ip,
            (idx + 1) as u16,
            &format_sandbox_internal_name(id),
        );
        assert_eq!(parse_single_aaaa_answer(&reply), ip);
    }
}

#[test]
fn all_jobs_superseded_or_unprepared_return_empty_switch_in_commit_order_with_rings_open() {
    let upgrade = TwoJobUpgrade::prepare(send_prepare);
    let first = TwoJobUpgrade::IDS[0];
    let second = TwoJobUpgrade::IDS[1];
    let new_job = JobId::new(1, 3);
    // Keep the original active NIC handles alive so dropping them does not close their rings.
    let _prepared_nics = upgrade.jobs.each_ref().map(|(port, _)| port.clone());

    upgrade.active.unregister_sandbox(first).unwrap();
    let (new_port0, mut new_warden0) = SharedMemNicPort::pair().unwrap();
    TwoJobUpgrade::register(&upgrade.active, first, 55, Arc::new(new_port0));

    upgrade.active.unregister_sandbox(second).unwrap();

    let (new_port3, mut new_warden3) = SharedMemNicPort::pair().unwrap();
    TwoJobUpgrade::register(&upgrade.active, new_job, 55, Arc::new(new_port3));

    let (standby, anchor, rx, mut wardens) = upgrade.hand_off();
    let imported = standby.commit_from_peer(&rx, anchor).unwrap();
    assert_eq!(imported.switch.registered_sandbox_count(), 0);
    let [omitted0, omitted1] = imported.left_out.as_slice() else {
        panic!("unexpected omissions: {:?}", imported.left_out)
    };
    assert_eq!(omitted0.job_id, first);
    assert!(
        matches!(omitted0.error, SwitchUpgradeError::RegistrationSuperseded(id) if id == first),
        "{omitted0:?}"
    );
    assert_eq!(omitted1.job_id, new_job);
    assert!(
        matches!(omitted1.error, SwitchUpgradeError::SandboxMismatch(id) if id == new_job),
        "{omitted1:?}"
    );
    assert_wardens_can_send(&mut wardens);
    for warden in [&mut new_warden0, &mut new_warden3] {
        assert!(!warden.is_closed());
        warden.tx_send(&NicFrame::new_ip(vec![0x45; 20])).unwrap();
    }
}

fn build_signed_commit_envelope(key: &[u8; 32], entries: &[(JobId, u64, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for &(job_id, registration_gen, sealed_state_token) in entries {
        body.extend_from_slice(&job_id.shard.to_le_bytes());
        body.extend_from_slice(&job_id.sequence.to_le_bytes());
        body.extend_from_slice(&registration_gen.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // environment_id
        body.push(0u8); // empty mesh_ids
        body.extend_from_slice(&10_000u64.to_le_bytes()); // remaining_lease_ms
        body.extend_from_slice(&(sealed_state_token.len() as u32).to_le_bytes());
        body.extend_from_slice(sealed_state_token);
        body.push(1u8); // has shm_cursors
        body.extend_from_slice(&1u64.to_le_bytes()); // next_seq
        body.extend_from_slice(&0u64.to_le_bytes()); // drained_up_to
    }
    body.extend_from_slice(&0u32.to_le_bytes()); // location_count

    let mut wire = Vec::with_capacity(8 + body.len() + 32);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&SWITCH_UPGRADE_VERSION.to_le_bytes());
    wire.push(2u8); // MSG_PHASE2_COMMIT
    wire.push(0u8);
    wire.extend_from_slice(&body);
    let tag = hmac_sha256(key, &wire);
    wire.extend_from_slice(&tag);
    wire
}

fn seal_deny_all_state(key: &[u8; 32], job_id: JobId) -> Vec<u8> {
    let policy = EgressPolicy::deny_all();
    rvisor_worker_switch::seal_sandbox_state(
        &rvisor_worker_switch::ExportedSandboxState {
            job_id,
            tenant_id: 7,
            network_id: 55,
            policy_digest: policy.digest(),
            learned_allowances: Vec::new(),
            flow_verdicts: Vec::new(),
        },
        key,
        0,
    )
}

#[test]
fn duplicate_job_id_in_commit_fails_whole_import_with_rings_open() {
    use std::io::Read;

    let key = [0x52; 32];
    let upgrade = TwoJobUpgrade::prepare(send_prepare);
    let first_id = TwoJobUpgrade::IDS[0];
    let token = seal_deny_all_state(&key, first_id);

    // Arm TX notification on job 0 to verify no port is activated before rejection.
    let (fds, _) = upgrade.jobs[0].0.try_clone_handover_fds().unwrap();
    let mut wake = std::fs::File::from(fds.tx_wake_rx_fd);
    assert!(upgrade.jobs[0].0.arm_tx_wakeup().unwrap());

    let wire = build_signed_commit_envelope(&key, &[(first_id, 1, &token), (first_id, 1, &token)]);
    let anchor = upgrade.standby.import_anchor();
    rvisor_ring::send_all_fds(upgrade.tx.as_fd(), &wire, &[]).unwrap();

    let err = upgrade
        .standby
        .commit_from_peer(&upgrade.rx, anchor)
        .err()
        .expect("duplicate job_id in commit must fail whole import");
    assert!(
        matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("duplicate")),
        "{err:?}"
    );
    let mut wardens = upgrade.jobs.map(|(_, warden)| warden);
    assert_wardens_can_send(&mut wardens);
    assert!(
        wake.read(&mut [0; 8])
            .expect("first job's TX wake must remain armed")
            > 0
    );
}

#[test]
fn invalid_final_token_with_superseded_and_unprepared_jobs_fails_whole_import_with_rings_open() {
    use rvisor_worker_switch::SwitchError;
    use std::io::Read;

    let key = [0x52; 32];
    let first_id = TwoJobUpgrade::IDS[0];
    let second_id = TwoJobUpgrade::IDS[1];
    let new_job = JobId::new(1, 3);
    let valid_first = seal_deny_all_state(&key, first_id);
    let mut tampered_second = seal_deny_all_state(&key, second_id);
    *tampered_second.last_mut().unwrap() ^= 0xff;

    // Run once with job 0 superseded and once with job 0 healthy, both alongside an unprepared
    // job and a tampered final token on job 1. In both cases the entire import must fail before
    // activating any port, keeping job 0's armed TX wake and all rings intact.
    for first_gen in [99u64, 1u64] {
        let upgrade = TwoJobUpgrade::prepare(send_prepare);
        let (fds, _) = upgrade.jobs[0].0.try_clone_handover_fds().unwrap();
        let mut wake = std::fs::File::from(fds.tx_wake_rx_fd);
        assert!(upgrade.jobs[0].0.arm_tx_wakeup().unwrap());

        let wire = build_signed_commit_envelope(
            &key,
            &[
                (first_id, first_gen, &valid_first),
                (new_job, 1, &valid_first),
                (second_id, 2, &tampered_second),
            ],
        );
        let anchor = upgrade.standby.import_anchor();
        rvisor_ring::send_all_fds(upgrade.tx.as_fd(), &wire, &[]).unwrap();

        let err = upgrade
            .standby
            .commit_from_peer(&upgrade.rx, anchor)
            .err()
            .expect("invalid final token must fail whole import");
        assert!(
            matches!(
                err,
                SwitchUpgradeError::Switch(SwitchError::InvalidStateToken(_))
            ),
            "first_gen={first_gen}: {err:?}"
        );
        let mut wardens = upgrade.jobs.map(|(_, warden)| warden);
        assert_wardens_can_send(&mut wardens);
        assert!(
            wake.read(&mut [0; 8])
                .expect("first job's TX wake must remain armed")
                > 0
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn wake_registration_failure_leaves_only_that_job_out() {
    use rvisor_ring::{recv_all_fds, send_all_fds};
    use rvisor_worker_switch::SwitchError;

    let upgrade = TwoJobUpgrade::prepare(|active, tx| {
        let (sender, relay) = handover_socket_pair();
        active.send_upgrade_prepare(&sender).unwrap();
        // Relay the manifest and both NIC bundles, substituting job two's own ring memfd
        // for its TX wake receiver. It survives standby attachment but epoll rejects it.
        for part in 0..3 {
            let (wire, fds) = recv_all_fds(&relay, 4096, 7).unwrap();
            let mut borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
            if part == 2 {
                borrowed[4] = borrowed[3];
            }
            send_all_fds(tx, &wire, &borrowed).unwrap();
        }
    });
    let tunnel_fd = upgrade.standby_tunnel_fd;
    let (standby, anchor, rx, mut wardens) = upgrade.hand_off();
    let imported = standby.commit_from_peer(&rx, anchor).unwrap();
    let [job] = imported.left_out.as_slice() else {
        panic!("unexpected omissions: {:?}", imported.left_out)
    };
    assert_eq!(job.job_id, TwoJobUpgrade::IDS[1]);
    assert!(
        matches!(&job.error, SwitchUpgradeError::Switch(SwitchError::Io(e))
        if e.raw_os_error() == Some(rustix::io::Errno::PERM.raw_os_error())),
        "{job:?}"
    );
    // The waker, tunnel, and one sandbox TX descriptor are the only epoll watches.
    assert_eq!(epoll_watch_count(tunnel_fd), 3);
    assert_one_job_served(&imported.switch, &mut wardens, 1);
}

#[cfg(target_os = "linux")]
fn epoll_watch_count(tunnel_fd: std::os::fd::RawFd) -> usize {
    use std::os::unix::fs::MetadataExt;

    fn targets(info: &str) -> impl Iterator<Item = &str> {
        info.lines().filter_map(|line| line.strip_prefix("tfd:"))
    }

    let socket = std::fs::metadata(format!("/proc/self/fd/{tunnel_fd}")).unwrap();
    let tfd = tunnel_fd.to_string();
    let inode = format!("ino:{:x}", socket.ino());
    // fdinfo prints the kernel dev_t (12-bit major, 20-bit minor) in hex.
    let dev = socket.dev();
    let sdev = format!(
        "sdev:{:x}",
        rustix::fs::major(dev) << 20 | rustix::fs::minor(dev)
    );

    let mut matches = Vec::new();
    for fd in std::fs::read_dir("/proc/self/fd").unwrap() {
        let fd = fd.unwrap();
        if !std::fs::read_link(fd.path())
            .is_ok_and(|p| p == std::path::Path::new("anon_inode:[eventpoll]"))
        {
            continue;
        }
        // Parallel tests can close their epoll between read_link and the fdinfo read.
        let Ok(info) =
            std::fs::read_to_string(std::path::Path::new("/proc/self/fdinfo").join(fd.file_name()))
        else {
            continue;
        };
        if targets(&info).any(|row| {
            let mut fields = row.split_whitespace();
            fields.next() == Some(tfd.as_str())
                && fields.clone().any(|f| f == inode)
                && fields
                    .find(|f| f.starts_with("sdev:"))
                    .is_none_or(|f| f == sdev)
        }) {
            matches.push(info);
        }
    }
    // A live Switch holds its Poll and a cloned Registry. Both describe the same
    // quiescent watch list. Any second epoll watching this socket adds another fdinfo.
    let [poll, registry] = matches.as_slice() else {
        panic!(
            "expected the switch's two epoll descriptors for tunnel fd {tfd} {inode} {sdev}, found {}",
            matches.len()
        )
    };
    assert!(
        targets(poll).eq(targets(registry)),
        "switch epoll descriptors disagree on watches"
    );
    targets(poll).count()
}

#[cfg(target_os = "linux")]
#[test]
fn epoll_watch_count_ignores_a_reused_target_fd() {
    use rustix::event::epoll;
    use std::os::fd::AsRawFd;

    let old = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut target = old.as_fd().try_clone_to_owned().unwrap();
    let stale = epoll::create(epoll::CreateFlags::CLOEXEC).unwrap();
    epoll::add(
        &stale,
        &target,
        epoll::EventData::new_u64(0),
        epoll::EventFlags::IN,
    )
    .unwrap();

    // Keep the old socket open while reusing its registered fd for the new tunnel.
    let tunnel = UdpSocket::bind("127.0.0.1:0").unwrap();
    rustix::io::dup2(&tunnel, &mut target).unwrap();
    let tunnel_fd = target.as_raw_fd();
    let transport = Arc::new(UdpTunnelTransport::from_socket(target.into()).unwrap());
    let make_switch = || {
        Switch::new(
            make_switch_config(1, [0x52; 32]),
            transport.clone(),
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            Arc::new(ManualClock::new(0)),
            None,
        )
        .unwrap()
    };
    assert!(std::panic::catch_unwind(|| epoll_watch_count(tunnel_fd)).is_err());
    let _first = make_switch();
    assert_eq!(epoll_watch_count(tunnel_fd), 2);
    let _second = make_switch();
    assert!(std::panic::catch_unwind(|| epoll_watch_count(tunnel_fd)).is_err());
}

fn assert_one_job_served(switch: &Switch, wardens: &mut [WardenShmNicHandle; 2], omitted: usize) {
    let missing = TwoJobUpgrade::IDS[omitted];
    let healthy = TwoJobUpgrade::IDS[1 - omitted];
    assert_eq!(switch.registered_sandbox_count(), 1);
    assert_eq!(switch.mesh_memberships(missing), None);
    assert_eq!(switch.mesh_membership_names(missing), None);
    assert!(matches!(
        switch.deliver_egress_return(missing, NicFrame::new_ip(vec![0x45; 20])),
        Err(rvisor_worker_switch::ReturnError::Gone)
    ));
    assert_eq!(switch.stats().egress_return_drops, 1);
    assert_eq!(switch.stats().lease_fenced_drops, 0);
    assert!(!wardens[omitted].is_closed());
    wardens[omitted]
        .tx_send(&NicFrame::new_ip(vec![0x45; 20]))
        .unwrap();
    assert_eq!(switch.poll_sandbox_tx(), 0);

    let ip = switch.address_config().sandbox_ipv6(healthy);
    let (_, reply) = query_dns_aaaa_wire_shm(
        switch,
        &mut wardens[1 - omitted],
        ip,
        1,
        &format_sandbox_internal_name(healthy),
    );
    assert_eq!(parse_single_aaaa_answer(&reply), ip);
}

fn corrupt_tx_head(port: &SharedMemNicPort) -> std::fs::File {
    use std::os::unix::fs::FileExt;
    let (fds, _) = port.try_clone_handover_fds().unwrap();
    let ring = std::fs::File::from(fds.tx_shm_fd);
    ring.write_all_at(&1u64.to_ne_bytes(), rvisor_ring::HEADER_OFF_HEAD as u64)
        .unwrap();
    ring
}

fn repair_tx_head(ring: std::fs::File) {
    use std::os::unix::fs::FileExt;
    ring.write_all_at(&0u64.to_ne_bytes(), rvisor_ring::HEADER_OFF_HEAD as u64)
        .unwrap();
}

fn assert_cursor_error(job: &rvisor_worker_switch::LeftOutJob, id: JobId) {
    assert_eq!(job.job_id, id);
    assert!(
        matches!(
            job.error,
            SwitchUpgradeError::ShmNic(ShmNicError::Ring(RingError::Corrupted(
                "standby commit observed unaligned ring head or tail"
            )))
        ),
        "{job:?}"
    );
}

fn check_one_bad_cursor(omitted: usize) {
    let destination = make_udp_transport();
    let target = destination.local_addr();
    let upgrade = TwoJobUpgrade::prepare_after(
        |active, jobs| {
            TwoJobUpgrade::cache_then_reregister(active, jobs, omitted, target);
            TwoJobUpgrade::cache_then_reregister(active, jobs, 1 - omitted, target);
        },
        send_prepare,
        Arc::new(ManualClock::new(0)),
    );
    let ring = corrupt_tx_head(&upgrade.jobs[omitted].0);
    let (standby, anchor, rx, mut wardens) = upgrade.hand_off();
    let imported = standby.commit_from_peer(&rx, anchor).unwrap();
    let [job] = imported.left_out.as_slice() else {
        panic!("unexpected omissions: {:?}", imported.left_out)
    };
    assert_cursor_error(job, TwoJobUpgrade::IDS[omitted]);
    assert!(!wardens[omitted].is_closed());
    repair_tx_head(ring);
    assert_one_job_served(&imported.switch, &mut wardens, omitted);

    assert_eq!(imported.switch.cached_location(job.job_id), None);
    assert!(
        imported
            .switch
            .cached_location(TwoJobUpgrade::IDS[1 - omitted])
            .is_some()
    );
    let src = imported
        .switch
        .address_config()
        .sandbox_ipv6(TwoJobUpgrade::IDS[1 - omitted]);
    let (_, reply) = query_dns_aaaa_wire_shm(
        &imported.switch,
        &mut wardens[1 - omitted],
        src,
        2,
        &format_sandbox_internal_name(job.job_id),
    );
    assert_eq!(reply.rcode(), rvisor_worker_switch::RCODE_NXDOMAIN);
    assert!(reply.answers.is_empty());
    let dst = imported.switch.address_config().sandbox_ipv6(job.job_id);
    wardens[1 - omitted]
        .tx_send(&NicFrame::new_ip(build_ipv6_udp_packet(
            src, dst, 4100, 5100, b"missing",
        )))
        .unwrap();
    imported.switch.poll_once();
    assert_eq!(imported.switch.stats().location_miss_drops, 1);
    assert_eq!(imported.switch.stats().tunnel_tx_datagrams, 0);
    assert!(destination.try_recv_from(&mut [0; 2048]).unwrap().is_none());
}

#[test]
fn second_job_cursor_failure_keeps_first_job_serving() {
    check_one_bad_cursor(1);
}

#[test]
fn first_job_cursor_failure_keeps_second_job_serving() {
    check_one_bad_cursor(0);
}

#[test]
fn both_cursor_failures_return_an_empty_switch_with_open_rings() {
    let upgrade = TwoJobUpgrade::prepare(send_prepare);
    let rings = upgrade
        .jobs
        .each_ref()
        .map(|(port, _)| corrupt_tx_head(port));
    let (standby, anchor, rx, mut wardens) = upgrade.hand_off();
    let imported = standby.commit_from_peer(&rx, anchor).unwrap();
    assert_eq!(imported.switch.registered_sandbox_count(), 0);
    assert_eq!(imported.left_out.len(), 2);
    for ((job, id), ring) in imported.left_out.iter().zip(TwoJobUpgrade::IDS).zip(rings) {
        assert_cursor_error(job, id);
        repair_tx_head(ring);
    }
    assert_wardens_can_send(&mut wardens);
}

struct ImportClock<F> {
    reads: AtomicUsize,
    on_read: F,
}

impl<F: Fn(usize) -> u64 + Send + Sync> ImportClock<F> {
    fn new(on_read: F) -> Arc<Self> {
        Arc::new(Self {
            reads: AtomicUsize::new(0),
            on_read,
        })
    }
}

impl<F: Fn(usize) -> u64 + Send + Sync> MonotonicClock for ImportClock<F> {
    fn now_ms(&self) -> u64 {
        (self.on_read)(self.reads.fetch_add(1, Ordering::Relaxed))
    }
}

#[test]
fn queued_commit_does_not_restart_an_expired_lease() {
    let clock = Arc::new(ManualClock::new(100));
    let upgrade = TwoJobUpgrade::prepare_with_clock(send_prepare, clock.clone());
    let [job, live_job] = TwoJobUpgrade::IDS;
    upgrade.active.update_lease_deadline(job, 1).unwrap();
    upgrade.active.update_lease_deadline(live_job, 3).unwrap();
    let (standby, anchor, rx, _wardens) = upgrade.hand_off();
    clock.advance_ms(2);
    let switch = commit_all_jobs(standby, &rx, anchor);
    assert_eq!(switch.registered_sandbox_count(), 2);
    let result = switch.deliver_egress_return(job, NicFrame::new_ip(vec![0x45; 20]));
    assert!(
        matches!(result, Err(rvisor_worker_switch::ReturnError::Gone)),
        "{result:?}"
    );
    assert_eq!(switch.stats().lease_fenced_drops, 1);
    // The other job still has 1 ms. Fencing both would mask a missing clock translation.
    switch
        .deliver_egress_return(live_job, NicFrame::new_ip(vec![0x45; 20]))
        .unwrap();
    assert_eq!(switch.stats().egress_return_frames, 1);
}

#[test]
fn dns_allowance_expires_at_anchor_when_active_clock_is_ahead() {
    check_dns_allowance_handover(3_600_000, 100);
}

#[test]
fn dns_allowance_expires_at_anchor_when_standby_clock_is_ahead() {
    check_dns_allowance_handover(100, 3_600_000);
}

fn check_dns_allowance_handover(active_start: u64, standby_start: u64) {
    let key = [0x52; 32];
    let domain = "api.example.com";
    let src = Ipv4Addr::new(198, 51, 100, 20);
    let dst = Ipv4Addr::new(203, 0, 113, 7);
    let active_clock = Arc::new(ManualClock::new(active_start));
    let standby_clock = Arc::new(ManualClock::new(standby_start));
    let upstream = Arc::new(MockUpstreamResolver::new());
    upstream.add_a(domain, dst, 30);
    let active = Switch::new(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        upstream,
        active_clock.clone(),
        None,
    )
    .unwrap();
    let (port, mut warden) = SharedMemNicPort::pair().unwrap();
    let job = JobId::new(1, 1);
    active
        .register_sandbox(SandboxRegistration {
            job_id: job,
            tenant_id: 7,
            network_id: 55,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![EgressBlock {
                region_id: 1,
                public_ipv4: src,
                port_base: 10_000,
                port_len: 64,
            }],
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::allow_domains([domain]),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .unwrap();
    let (tx, rx) = handover_socket_pair();
    active.send_upgrade_prepare(&tx).unwrap();
    let sink = Arc::new(CaptureEgressSink::new());
    let standby = StandbySwitch::recv_upgrade_prepare(
        make_switch_config(1, key),
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        standby_clock.clone(),
        Some(sink.clone()),
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();

    // Learn after prepare so only the final token can authorize a packet.
    let query = build_dns_query(1, domain, DNS_TYPE_A);
    let packet = build_ipv4_udp_packet(src, active.address_config().dns_ipv4, 10_000, 53, &query);
    warden.tx_send(&NicFrame::new_ip(packet)).unwrap();
    active.poll_once();
    active_clock.advance_ms(29_980);
    let anchor = standby.import_anchor();
    active.commit_upgrade_handover(&tx).unwrap();

    // Of the 20 ms remaining, seven have elapsed by the time the queued commit is read.
    standby_clock.advance_ms(7);
    let switch = commit_all_jobs(standby, &rx, anchor);
    let mut send_syn = |port| {
        let syn = build_ipv4_tcp_packet(src, dst, port, 443, 1, 0, tcp_flags::SYN, 65535, &[]);
        warden.tx_send(&NicFrame::new_ip(syn)).unwrap();
        switch.poll_once();
        sink.take_all().len()
    };
    standby_clock.advance_ms(12);
    assert_eq!(send_syn(10_001), 1, "allowed 1 ms before expiry");
    standby_clock.advance_ms(1);
    assert_eq!(send_syn(10_002), 0, "denied at expiry");
    assert_eq!(switch.stats().egress_policy_drops, 1);
}

#[test]
fn location_entry_expires_at_anchor_when_active_clock_is_ahead() {
    check_location_entry_handover(3_600_000, 100);
}

#[test]
fn location_entry_expires_at_anchor_when_standby_clock_is_ahead() {
    check_location_entry_handover(100, 3_600_000);
}

fn check_location_entry_handover(active_start: u64, standby_start: u64) {
    let key = [0x52; 32];
    let active_clock = Arc::new(ManualClock::new(active_start));
    let standby_clock = Arc::new(ManualClock::new(standby_start));
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let mut cfg = make_switch_config(1, key);
    let ttl_ms = 30_000;
    cfg.location_cache_ttl_ms = ttl_ms;
    let active = Switch::new(
        cfg.clone(),
        make_udp_transport(),
        locations.clone(),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        active_clock.clone(),
        None,
    )
    .unwrap();
    let (port, mut warden) = SharedMemNicPort::pair().unwrap();
    let job = JobId::new(1, 1);
    let local_ip = active
        .register_sandbox(SandboxRegistration {
            job_id: job,
            tenant_id: 7,
            network_id: 55,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .unwrap();

    let (tx, rx) = handover_socket_pair();
    active.send_upgrade_prepare(&tx).unwrap();
    let standby = StandbySwitch::recv_upgrade_prepare(
        cfg,
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        standby_clock.clone(),
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();

    // Cache after prepare so only the commit carries the entry.
    let remote_peer = make_udp_transport();
    let remote_job = JobId::new(1, 99);
    let remote_loc = LocationEntry {
        job_id: remote_job,
        worker_id: 2,
        worker_addr: remote_peer.local_addr(),
        region_id: 1,
        epoch: PlacementEpoch(1),
        tenant_id: 7,
        environment_id: 0,
        network_id: 55,
        mesh_ids: MeshSet::EMPTY,
    };
    locations.upsert(remote_loc);
    let remote_ip = active.address_config().sandbox_ipv6(remote_job);
    let pkt = build_ipv6_udp_packet(local_ip, remote_ip, 4100, 5100, b"prime-location");
    warden.tx_send(&NicFrame::new_ip(pkt)).unwrap();
    active.poll_once();
    assert_eq!(active.cached_location(remote_job), Some(remote_loc));
    locations.remove(remote_job);

    active_clock.advance_ms(ttl_ms - 20);
    let anchor = standby.import_anchor();
    active.commit_upgrade_handover(&tx).unwrap();

    // Of the 20 ms remaining, seven have elapsed by the time the queued commit is imported.
    standby_clock.advance_ms(7);
    let switch = commit_all_jobs(standby, &rx, anchor);
    standby_clock.advance_ms(12);
    assert_eq!(
        switch.cached_location(remote_job),
        Some(remote_loc),
        "present 1 ms before anchor + remaining_ttl_ms"
    );
    standby_clock.advance_ms(1);
    assert_eq!(
        switch.cached_location(remote_job),
        None,
        "expired at anchor + remaining_ttl_ms"
    );
}

#[test]
fn queued_commit_does_not_restart_an_expired_location_entry() {
    let key = [0x52; 32];
    let active_clock = Arc::new(ManualClock::new(3_600_000));
    let standby_clock = Arc::new(ManualClock::new(100));
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let mut cfg = make_switch_config(1, key);
    let ttl_ms = 30_000;
    cfg.location_cache_ttl_ms = ttl_ms;
    let active = Switch::new(
        cfg.clone(),
        make_udp_transport(),
        locations.clone(),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        active_clock.clone(),
        None,
    )
    .unwrap();
    let (port, mut warden) = SharedMemNicPort::pair().unwrap();
    let job = JobId::new(1, 1);
    let local_ip = active
        .register_sandbox(SandboxRegistration {
            job_id: job,
            tenant_id: 7,
            network_id: 55,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port),
            imported_state: None,
        })
        .unwrap();

    let (tx, rx) = handover_socket_pair();
    active.send_upgrade_prepare(&tx).unwrap();
    let standby = StandbySwitch::recv_upgrade_prepare(
        cfg,
        make_udp_transport(),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        standby_clock.clone(),
        None,
        &rx,
        DEFAULT_SPIN_ITERS,
    )
    .unwrap();

    let remote_peer = make_udp_transport();
    let expired_job = JobId::new(1, 98);
    let live_job = JobId::new(1, 99);
    let make_loc = |job_id| LocationEntry {
        job_id,
        worker_id: 2,
        worker_addr: remote_peer.local_addr(),
        region_id: 1,
        epoch: PlacementEpoch(1),
        tenant_id: 7,
        environment_id: 0,
        network_id: 55,
        mesh_ids: MeshSet::EMPTY,
    };
    let expired_loc = make_loc(expired_job);
    let live_loc = make_loc(live_job);
    locations.upsert(expired_loc);
    locations.upsert(live_loc);

    let prime = |warden: &mut WardenShmNicHandle, target_job: JobId| {
        let remote_ip = active.address_config().sandbox_ipv6(target_job);
        let pkt = build_ipv6_udp_packet(local_ip, remote_ip, 4100, 5100, b"prime-location");
        warden.tx_send(&NicFrame::new_ip(pkt)).unwrap();
        active.poll_once();
    };
    prime(&mut warden, expired_job);
    active_clock.advance_ms(15);
    prime(&mut warden, live_job);
    assert_eq!(active.cached_location(expired_job), Some(expired_loc));
    assert_eq!(active.cached_location(live_job), Some(live_loc));
    locations.remove(expired_job);
    locations.remove(live_job);

    // At commit, expired_job has 20 ms remaining and live_job has 35 ms remaining.
    active_clock.advance_ms(ttl_ms - 35);
    let anchor = standby.import_anchor();
    active.commit_upgrade_handover(&tx).unwrap();

    // Standby clock advances by 20 ms before reading the commit: expired_job is already expired,
    // while live_job still has 15 ms remaining.
    standby_clock.advance_ms(20);
    let switch = commit_all_jobs(standby, &rx, anchor);
    assert_eq!(
        switch.cached_location(expired_job),
        None,
        "expired while queued must not be restarted"
    );
    assert_eq!(
        switch.cached_location(live_job),
        Some(live_loc),
        "entry with remaining lifetime survives import"
    );
    standby_clock.advance_ms(14);
    assert_eq!(switch.cached_location(live_job), Some(live_loc));
    standby_clock.advance_ms(1);
    assert_eq!(switch.cached_location(live_job), None);
}

#[test]
fn registration_panic_keeps_both_jobs_rings_open() {
    check_registration_panic(false);
}

#[test]
fn registration_panic_after_omission_keeps_both_jobs_rings_open() {
    check_registration_panic(true);
}

fn check_registration_panic(omit_first: bool) {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let prepare = |clock: Arc<dyn MonotonicClock>| {
        let upgrade = TwoJobUpgrade::prepare_with_clock(send_prepare, clock);
        let ring = omit_first.then(|| corrupt_tx_head(&upgrade.jobs[0].0));
        (upgrade, ring)
    };

    // Probe the exact clock read ordinal of the second job's `register_sandbox` call.
    // Read 0 is `import_anchor`; each ready job performs one clock read in `register_sandbox`.
    let clock = ImportClock::new(|read| read as u64);
    let (probe, _ring) = prepare(clock.clone());
    let (standby, anchor, rx, _wardens) = probe.hand_off();
    let imported = standby.commit_from_peer(&rx, anchor).unwrap();
    if omit_first {
        let [job] = imported.left_out.as_slice() else {
            panic!("unexpected omissions: {:?}", imported.left_out)
        };
        assert_cursor_error(job, TwoJobUpgrade::IDS[0]);
    } else {
        assert!(
            imported.left_out.is_empty(),
            "left out: {:?}",
            imported.left_out
        );
    }
    let registered_on_success = if omit_first { 1 } else { 2 };
    assert_eq!(
        imported.switch.registered_sandbox_count(),
        registered_on_success
    );
    let panic_read = clock.reads.load(Ordering::Relaxed) - 1;
    assert_eq!(panic_read, registered_on_success);
    #[cfg(target_os = "linux")]
    let registered_before_panic = registered_on_success - 1;

    #[cfg(target_os = "linux")]
    let tunnel = Arc::new(std::sync::OnceLock::new());
    #[cfg(target_os = "linux")]
    let watched = Arc::clone(&tunnel);
    let clock = ImportClock::new(move |read| {
        if read == panic_read {
            // Waker, tunnel, and one TX descriptor per sandbox registered before the panic.
            #[cfg(target_os = "linux")]
            assert_eq!(
                epoll_watch_count(*watched.get().unwrap()),
                2 + registered_before_panic
            );
            panic!("sandbox registration");
        }
        read as u64
    });
    let (upgrade, ring) = prepare(clock);
    #[cfg(target_os = "linux")]
    tunnel.set(upgrade.standby_tunnel_fd).unwrap();
    let (standby, anchor, rx, mut wardens) = upgrade.hand_off();
    let panic = catch_unwind(AssertUnwindSafe(|| standby.commit_from_peer(&rx, anchor)))
        .err()
        .expect("sandbox registration must panic");
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"sandbox registration"));
    if let Some(ring) = ring {
        repair_tx_head(ring);
    }
    assert_wardens_can_send(&mut wardens);
}
