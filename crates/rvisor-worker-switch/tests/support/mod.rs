//! The in-process sandbox and worker shared by the uplink test, benchmark and example: a
//! sandbox-side `NetStack` with an egress port block behind its shared-memory NIC and pump, and
//! the `Switch` with its loop and the host-socket uplink.

#![allow(dead_code)]

mod fd_limit;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_net::abi::{AF_INET, MsgFlags, SOL_SOCKET};
use rvisor_kernel_net::addr::{JobId as NetJobId, SandboxNetworkIdentity};
use rvisor_kernel_net::nat::EgressPortBlock;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr, TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::udp::UdpSocketId;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{CapturedFrame, NicFrameMeta as NetNicMeta, VecTxSink};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_ring::NicFrameMeta as RingNicMeta;
use rvisor_worker_switch::{
    DNS_TYPE_A, DNS_TYPE_AAAA, DnsMessage, EgressBlock, EgressPolicy, HostSocketUplink,
    HostUplinkConfig, HostUplinkStats, InMemoryAliasDirectory, InMemoryLocationDirectory,
    InMemoryNicPort, LocationEntry, ManualClock, MeshMemberships, MockUpstreamResolver, NicFrame,
    NicPort, RCODE_NOERROR, RCODE_NXDOMAIN, RateLimits, SandboxRegistration, SharedMemNicPort,
    ShmNicError, Switch, SwitchConfig, SystemMonotonicClock, TransportMeta, UdpTunnelTransport,
    UpstreamResolver, WardenNicDriver, WardenNicHandle, WardenShmNicPump, build_dns_query,
    build_ipv6_tcp_packet, build_ipv6_udp_packet, encode_dns_name, parse_ip_packet, tcp_flags,
    verify_tcp_checksum,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr as StdSocketAddr};

pub const REGION: u16 = 1;
pub const PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 10);
pub const DNS_PROXY: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 53);
pub const WAIT: Duration = Duration::from_secs(20);

pub const EAGAIN: i32 = 11;
pub const SO_ERROR: i32 = 4;

pub fn wait_until(what: &str, done: impl FnMut() -> bool) {
    wait_until_for(what, WAIT, done);
}

pub fn wait_until_for(what: &str, budget: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + budget;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

// ============================================================================
// The sandbox side: a NetStack behind a shared-memory NIC pump
// ============================================================================

pub struct StackDriver {
    pub stack: Arc<NetStack>,
    epoch: Instant,
    pending_tx: Mutex<VecDeque<CapturedFrame>>,
    /// The pump's TX kick, run when receiving left frames to send (ACKs), as the warden's
    /// `NetSubsystem::process_nic_rx` does.
    tx_waker: OnceLock<Arc<dyn Fn() + Send + Sync>>,
    pub counters: DriverCounters,
}

/// What the sandbox-side pump asked of its stack, for attributing time in benchmarks.
#[derive(Default)]
pub struct DriverCounters {
    pub rx_batches: AtomicU64,
    pub rx_frames: AtomicU64,
    pub rx_bytes: AtomicU64,
    pub rx_ns: AtomicU64,
    pub tx_drains: AtomicU64,
    pub tx_frames: AtomicU64,
    pub tx_ns: AtomicU64,
}

impl StackDriver {
    pub fn now_us(&self) -> u64 {
        1_000_000 + self.epoch.elapsed().as_micros() as u64
    }

    fn wake_tx_if_pending(&self) {
        if self.stack.has_pending_tx()
            && let Some(wake) = self.tx_waker.get()
        {
            wake();
        }
    }
}

impl WardenNicDriver for StackDriver {
    fn process_rx_batch(&self, frames: &[(RingNicMeta, &[u8])]) {
        let batch: Vec<(NetNicMeta, &[u8])> = frames
            .iter()
            .map(|&(m, bytes)| (NetNicMeta::new(m.flags, m.gso_mss, m.payload_len), bytes))
            .collect();
        let t = Instant::now();
        let _ = self.stack.process_rx_batch(&batch, self.now_us());
        let c = &self.counters;
        c.rx_ns
            .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        c.rx_batches.fetch_add(1, Ordering::Relaxed);
        c.rx_frames
            .fetch_add(frames.len() as u64, Ordering::Relaxed);
        let bytes: usize = frames.iter().map(|(_, b)| b.len()).sum();
        c.rx_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.wake_tx_if_pending();
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(RingNicMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let t = Instant::now();
        let mut sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut sink, self.now_us());
        let c = &self.counters;
        c.tx_drains.fetch_add(1, Ordering::Relaxed);
        c.tx_frames
            .fetch_add(sink.frames.len() as u64, Ordering::Relaxed);
        let mut pending = self.pending_tx.lock().unwrap();
        pending.extend(sink.frames);
        let mut emitted = 0;
        while let Some(frame) = pending.pop_front() {
            let m = frame.meta;
            if emit(
                RingNicMeta::new(m.flags, m.gso_mss, m.payload_len),
                &frame.bytes,
            )
            .is_err()
            {
                pending.push_front(frame);
                break;
            }
            emitted += 1;
        }
        c.tx_ns
            .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        emitted
    }

    fn poll_timers(&self) {
        let _ = self.stack.poll_timers(self.now_us());
        self.wake_tx_if_pending();
    }

    fn next_timer_wait(&self) -> Option<Duration> {
        Some(Duration::from_millis(5))
    }
}

/// One sandbox: its stack, the pump that carries its frames, and blocking socket helpers.
pub struct Sandbox {
    pub job_id: JobId,
    pub stack: Arc<NetStack>,
    pub driver: Arc<StackDriver>,
    pub pump: WardenShmNicPump,
}

impl Sandbox {
    pub fn now_us(&self) -> u64 {
        self.driver.now_us()
    }

    pub fn try_connect(&self, remote: SocketAddr) -> Result<TcpSocketId, i32> {
        let sock = self.stack.tcp_socket(AF_INET).unwrap();
        let _ = self.stack.tcp_connect(sock, remote, self.now_us());
        self.pump.wake_tx();
        let mut state = None;
        wait_until("the sandbox's connect to finish", || {
            state = self.stack.tcp_state(sock);
            matches!(state, Some(TcpState::Established | TcpState::Closed) | None)
        });
        if state == Some(TcpState::Established) {
            return Ok(sock);
        }
        let mut err = [0u8; 4];
        let _ = self
            .stack
            .tcp_getsockopt(sock, SOL_SOCKET, SO_ERROR, &mut err, self.now_us());
        let _ = self.stack.tcp_close(sock, self.now_us());
        Err(i32::from_ne_bytes(err))
    }

    pub fn connect(&self, remote: SocketAddr) -> TcpSocketId {
        self.try_connect(remote).expect("sandbox connect")
    }

    /// Queue as much of `data` as the stack takes now.
    pub fn send_some(&self, sock: TcpSocketId, data: &[u8]) -> usize {
        let n = match self.stack.tcp_send(sock, data, self.now_us()) {
            Ok((n, _)) => n,
            Err(e) if e.0 == EAGAIN => 0,
            Err(e) => panic!("sandbox send: errno {}", e.0),
        };
        if n > 0 {
            self.pump.wake_tx();
        }
        n
    }

    pub fn send_all(&self, sock: TcpSocketId, data: &[u8]) {
        let mut sent = 0;
        wait_until("the sandbox's send", || {
            sent += self.send_some(sock, &data[sent..]);
            sent == data.len()
        });
    }

    /// `Some(0)` is end of stream, `None` nothing to read yet.
    pub fn recv_some(&self, sock: TcpSocketId, buf: &mut [u8]) -> Option<usize> {
        match self.stack.tcp_recv(sock, buf, false, self.now_us()) {
            Ok((n, _)) => {
                self.pump.wake_tx();
                Some(n)
            }
            Err(e) if e.0 == EAGAIN => None,
            Err(e) => panic!("sandbox recv: errno {}", e.0),
        }
    }

    pub fn recv_exact(&self, sock: TcpSocketId, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut got = 0;
        wait_until("the sandbox's recv", || {
            match self.recv_some(sock, &mut out[got..]) {
                Some(0) => panic!("end of stream after {got} of {len} bytes"),
                Some(n) => got += n,
                None => {}
            }
            got == len
        });
        out
    }

    pub fn recv_to_end(&self, sock: TcpSocketId) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let mut eof = false;
        wait_until("the sandbox's end of stream", || {
            match self.recv_some(sock, &mut buf) {
                Some(0) => eof = true,
                Some(n) => out.extend_from_slice(&buf[..n]),
                None => {}
            }
            eof
        });
        out
    }

    pub fn shutdown_write(&self, sock: TcpSocketId) {
        self.stack
            .tcp_shutdown(sock, false, true, self.now_us())
            .unwrap();
        self.pump.wake_tx();
    }

    pub fn close(&self, sock: TcpSocketId) {
        let _ = self.stack.tcp_close(sock, self.now_us());
        self.pump.wake_tx();
    }

    pub fn udp_socket(&self) -> UdpSocketId {
        self.stack.udp_socket(AF_INET).unwrap()
    }

    pub fn udp_send(&self, sock: UdpSocketId, payload: &[u8], to: SocketAddr) {
        self.stack
            .udp_sendto(sock, payload, Some(to), self.now_us())
            .unwrap();
        self.pump.wake_tx();
    }

    pub fn udp_recv(&self, sock: UdpSocketId) -> (Vec<u8>, SocketAddr) {
        let mut buf = vec![0u8; 65_536];
        let mut got = None;
        wait_until("a datagram for the sandbox", || {
            got = self
                .stack
                .udp_recvfrom(sock, &mut buf, MsgFlags::EMPTY)
                .ok();
            got.is_some()
        });
        let (n, from, _) = got.unwrap();
        buf.truncate(n);
        (buf, from)
    }

    /// Ask the switch's DNS proxy for `name`'s A records.
    pub fn resolve(&self, name: &str) -> Vec<Ipv4Addr> {
        let sock = self.udp_socket();
        let proxy = SocketAddr::new(IpAddrBytes::from_v4(DNS_PROXY), 53);
        self.udp_send(sock, &build_dns_query(0x1234, name, DNS_TYPE_A), proxy);
        let (reply, from) = self.udp_recv(sock);
        assert_eq!(from, proxy);
        let _ = self.stack.udp_close(sock);
        DnsMessage::parse(&reply)
            .unwrap()
            .answers
            .iter()
            .filter(|r| r.rtype == DNS_TYPE_A && r.rdata.len() == 4)
            .map(|r| Ipv4Addr::new(r.rdata[0], r.rdata[1], r.rdata[2], r.rdata[3]))
            .collect()
    }
}

// ============================================================================
// The worker side: Switch, its loop, and the uplink
// ============================================================================

pub struct World {
    pub switch: Arc<Switch>,
    pub uplink: Arc<HostSocketUplink>,
    switch_loop: Option<JoinHandle<()>>,
    next_sequence: AtomicU64,
}

impl World {
    /// A switch driven by [`Switch::run`], as the worker drives it: one epoll set, blocking
    /// when idle.
    pub fn new(uplink: HostUplinkConfig, upstream: Arc<dyn UpstreamResolver>) -> Self {
        Self::with_switch_config(
            SwitchConfig::new(1, REGION, [0x5a; 32], [0xc3; 32]),
            uplink,
            upstream,
        )
    }

    /// Like [`Self::new`], with a caller-supplied [`SwitchConfig`].
    pub fn with_switch_config(
        switch_config: SwitchConfig,
        uplink: HostUplinkConfig,
        upstream: Arc<dyn UpstreamResolver>,
    ) -> Self {
        fd_limit::raise_open_file_limit();
        let transport = Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap());
        let switch = Arc::new(
            Switch::new(
                switch_config,
                transport,
                Arc::new(InMemoryLocationDirectory::new()),
                Arc::new(InMemoryAliasDirectory::new()),
                upstream,
                Arc::new(SystemMonotonicClock::new()),
                None,
            )
            .unwrap(),
        );
        let uplink = HostSocketUplink::attach(&switch, uplink).unwrap();
        let sw = Arc::clone(&switch);
        let switch_loop = thread::Builder::new()
            .name("switch-loop".to_owned())
            .spawn(move || sw.run())
            .unwrap();
        Self {
            switch,
            uplink,
            switch_loop: Some(switch_loop),
            next_sequence: AtomicU64::new(1),
        }
    }

    /// Register a sandbox that owns ports 1024..1088 of [`PUBLIC_IP`].
    pub fn sandbox(&self, policy: EgressPolicy) -> Sandbox {
        self.sandbox_with_ports(policy, 64)
    }

    /// Register a sandbox that owns `port_len` ports of [`PUBLIC_IP`] from 1024.
    pub fn sandbox_with_ports(&self, policy: EgressPolicy, port_len: u16) -> Sandbox {
        self.sandbox_of(policy, port_len, 7)
    }

    /// The same for `tenant_id`.
    pub fn sandbox_of(&self, policy: EgressPolicy, port_len: u16, tenant_id: u64) -> Sandbox {
        let job_id = JobId::new(1, self.next_sequence.fetch_add(1, Ordering::Relaxed));
        let (port, warden_nic) = SharedMemNicPort::pair().unwrap();
        self.switch
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id,
                network_id: 70,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![EgressBlock {
                    region_id: REGION,
                    public_ipv4: PUBLIC_IP,
                    port_base: 1024,
                    port_len,
                }],
                dedicated_ingress_ips: vec![],
                egress_policy: policy,
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port) as Arc<dyn NicPort>,
                imported_state: None,
            })
            .unwrap();

        let identity =
            SandboxNetworkIdentity::new_default(NetJobId::new(job_id.shard, job_id.sequence));
        let stack = Arc::new(NetStack::new(identity, 4, TcpConfig::default()));
        stack.add_egress_block(EgressPortBlock::new(REGION, PUBLIC_IP, 1024, port_len));
        let driver = Arc::new(StackDriver {
            stack: Arc::clone(&stack),
            epoch: Instant::now(),
            pending_tx: Mutex::new(VecDeque::new()),
            tx_waker: OnceLock::new(),
            counters: DriverCounters::default(),
        });
        let pump = WardenShmNicPump::spawn_default(
            warden_nic,
            Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
        )
        .unwrap();
        let _ = driver.tx_waker.set(pump.tx_waker());
        Sandbox {
            job_id,
            stack,
            driver,
            pump,
        }
    }

    pub fn stats(&self) -> HostUplinkStats {
        self.uplink.stats()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.switch.stop();
        if let Some(h) = self.switch_loop.take() {
            let _ = h.join();
        }
    }
}

/// Extract the single `AAAA` answer IPv6 address from a `NOERROR` DNS reply.
pub fn parse_single_aaaa_answer(msg: &DnsMessage) -> Ipv6Addr {
    assert_eq!(msg.rcode(), RCODE_NOERROR);
    assert_eq!(msg.answers.len(), 1);
    let octets: [u8; 16] = msg.answers[0]
        .rdata
        .as_slice()
        .try_into()
        .expect("AAAA rdata must be 16 bytes");
    Ipv6Addr::from(octets)
}

/// Verify a negative DNS reply matches a reply for an unknown name byte-for-byte apart from the
/// 2-byte query id and the echoed question name.
pub fn assert_same_negative_dns_reply(
    actual_name: &str,
    actual_wire: &[u8],
    actual_msg: &DnsMessage,
    unknown_name: &str,
    unknown_wire: &[u8],
    unknown_msg: &DnsMessage,
) {
    assert_eq!(unknown_msg.rcode(), RCODE_NXDOMAIN);
    assert!(unknown_msg.answers.is_empty());
    assert!(unknown_msg.authorities.is_empty());
    assert!(unknown_msg.additional.is_empty());

    assert_eq!(actual_msg.rcode(), unknown_msg.rcode());
    assert_eq!(actual_msg.flags, unknown_msg.flags);
    assert_eq!(actual_msg.answers, unknown_msg.answers);
    assert_eq!(actual_msg.authorities, unknown_msg.authorities);
    assert_eq!(actual_msg.additional, unknown_msg.additional);

    let mut encoded_actual = Vec::new();
    encode_dns_name(&mut encoded_actual, actual_name);
    let mut encoded_unknown = Vec::new();
    encode_dns_name(&mut encoded_unknown, unknown_name);

    assert_eq!(&actual_wire[2..12], &unknown_wire[2..12]);
    assert_eq!(
        &actual_wire[12..12 + encoded_actual.len()],
        encoded_actual.as_slice()
    );
    assert_eq!(
        &unknown_wire[12..12 + encoded_unknown.len()],
        encoded_unknown.as_slice()
    );
    assert_eq!(
        &actual_wire[12 + encoded_actual.len()..],
        &unknown_wire[12 + encoded_unknown.len()..]
    );
}

// ============================================================================
// In-memory manual-clock mesh test cluster, UDP/TCP DNS and frame helpers
// ============================================================================

pub struct MeshCluster {
    pub locations: Arc<InMemoryLocationDirectory>,
    pub aliases: Arc<InMemoryAliasDirectory>,
    pub upstream: Arc<MockUpstreamResolver>,
    pub clock: Arc<ManualClock>,
    pub inter_region_key: [u8; 32],
    pub policy_token_key: [u8; 32],
}

impl MeshCluster {
    pub fn new() -> Self {
        Self {
            locations: Arc::new(InMemoryLocationDirectory::new()),
            aliases: Arc::new(InMemoryAliasDirectory::new()),
            upstream: Arc::new(MockUpstreamResolver::new()),
            clock: Arc::new(ManualClock::new(1_000)),
            inter_region_key: [0x3Cu8; 32],
            policy_token_key: [0xA5u8; 32],
        }
    }

    pub fn spawn_switch(&self, worker_id: u64, region_id: u16) -> Switch {
        let cfg = SwitchConfig::new(
            worker_id,
            region_id,
            self.inter_region_key,
            self.policy_token_key,
        );
        let bind_addr: StdSocketAddr = "127.0.0.1:0".parse().unwrap();
        let transport = Arc::new(UdpTunnelTransport::bind(bind_addr).expect("bind 127.0.0.1:0"));
        Switch::new(
            cfg,
            transport,
            Arc::clone(&self.locations) as Arc<dyn rvisor_worker_switch::LocationLookup>,
            Arc::clone(&self.aliases) as Arc<dyn rvisor_worker_switch::AliasDirectory>,
            Arc::clone(&self.upstream) as Arc<dyn UpstreamResolver>,
            Arc::clone(&self.clock) as Arc<dyn rvisor_worker_switch::MonotonicClock>,
            None,
        )
        .expect("create switch")
    }

    pub fn register(
        &self,
        sw: &Switch,
        job_id: JobId,
        tenant_id: u64,
        network_id: u64,
        meshes: impl Into<MeshMemberships>,
    ) -> (Ipv6Addr, WardenNicHandle) {
        self.register_in_env(sw, job_id, tenant_id, 0, network_id, meshes)
    }

    pub fn register_in_env(
        &self,
        sw: &Switch,
        job_id: JobId,
        tenant_id: u64,
        environment_id: u32,
        network_id: u64,
        meshes: impl Into<MeshMemberships>,
    ) -> (Ipv6Addr, WardenNicHandle) {
        let meshes = meshes.into();
        let mesh_ids = meshes.ids;
        let (port, warden) = InMemoryNicPort::pair(256);
        let ipv6 = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id,
                network_id,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port),
                imported_state: None,
            })
            .expect("register sandbox");
        if environment_id != 0 || !mesh_ids.is_empty() || !meshes.names.is_empty() {
            sw.set_mesh_memberships(job_id, environment_id, meshes)
                .expect("set_mesh_memberships");
        }
        self.locations.upsert(LocationEntry {
            job_id,
            worker_id: sw.worker_id(),
            worker_addr: sw.local_tunnel_addr(),
            region_id: sw.region_id(),
            epoch: PlacementEpoch(1),
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
        });
        (ipv6, warden)
    }
}

pub fn poll_until(what: &str, switches: &[&Switch], mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        let mut work = 0usize;
        for sw in switches {
            work += sw.poll_once();
        }
        if work == 0 {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

pub fn send_udp_v6(warden: &WardenNicHandle, src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8]) {
    let pkt = build_ipv6_udp_packet(src, dst, 4000, 5000, payload);
    warden.tx_send(NicFrame::new_ip(pkt)).expect("tx_send");
}

pub fn recv_one(warden: &WardenNicHandle) -> Option<NicFrame> {
    let mut out = Vec::new();
    warden.rx_recv_batch(&mut out, 1);
    out.into_iter().next()
}

pub fn query_dns_raw_wire(
    sw: &Switch,
    warden: &WardenNicHandle,
    src_ip: Ipv6Addr,
    src_port: u16,
    query_wire: &[u8],
) -> (Vec<u8>, DnsMessage) {
    let dns_ip = sw.address_config().dns_ipv6;
    let pkt = build_ipv6_udp_packet(src_ip, dns_ip, src_port, 53, query_wire);
    warden.tx_send(NicFrame::new_ip(pkt)).expect("tx_send");

    let mut reply = None;
    poll_until("DNS reply", &[sw], || {
        reply = recv_one(warden);
        reply.is_some()
    });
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

pub fn query_dns_aaaa_wire(
    sw: &Switch,
    warden: &WardenNicHandle,
    src_ip: Ipv6Addr,
    txid: u16,
    name: &str,
) -> (Vec<u8>, DnsMessage) {
    let query = build_dns_query(txid, name, DNS_TYPE_AAAA);
    query_dns_raw_wire(sw, warden, src_ip, 53000u16.wrapping_add(txid), &query)
}

pub fn query_dns_aaaa(
    sw: &Switch,
    warden: &WardenNicHandle,
    src_ip: Ipv6Addr,
    txid: u16,
    name: &str,
) -> DnsMessage {
    query_dns_aaaa_wire(sw, warden, src_ip, txid, name).1
}

#[allow(clippy::too_many_arguments)]
pub fn send_tcp_v6(
    warden: &WardenNicHandle,
    src: Ipv6Addr,
    dst: Ipv6Addr,
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
) {
    let pkt = build_ipv6_tcp_packet(
        src, dst, src_port, dst_port, seq, ack, flags, 65535, payload,
    );
    warden.tx_send(NicFrame::new_ip(pkt)).expect("tx_send TCP");
}

pub fn recv_tcp_frame(switches: &[&Switch], warden: &WardenNicHandle, what: &str) -> NicFrame {
    let mut got = None;
    poll_until(what, switches, || {
        got = recv_one(warden);
        got.is_some()
    });
    got.unwrap()
}

pub struct TcpDnsClient {
    src_ip: Ipv6Addr,
    dns_ip: Ipv6Addr,
    src_port: u16,
    client_seq: u32,
    server_seq: u32,
}

impl TcpDnsClient {
    pub fn open(sw: &Switch, warden: &WardenNicHandle, src_ip: Ipv6Addr, src_port: u16) -> Self {
        let dns_ip = sw.address_config().dns_ipv6;
        let client_isn = 10_000u32;
        send_tcp_v6(
            warden,
            src_ip,
            dns_ip,
            src_port,
            53,
            client_isn,
            0,
            tcp_flags::SYN,
            &[],
        );
        let reply = recv_tcp_frame(&[sw], warden, "TCP/53 SYN-ACK");
        let parsed = parse_ip_packet(&reply.payload).expect("valid IPv6 TCP/53 SYN-ACK");
        assert_eq!(parsed.src_ip, IpAddr::V6(dns_ip));
        let TransportMeta::Tcp {
            src_port: 53,
            dst_port,
            seq,
            ack,
            flags,
            ..
        } = parsed.transport
        else {
            panic!("expected TCP/53 SYN-ACK");
        };
        assert_eq!(dst_port, src_port);
        assert_eq!(
            flags & (tcp_flags::SYN | tcp_flags::ACK),
            tcp_flags::SYN | tcp_flags::ACK
        );
        assert_eq!(ack, client_isn.wrapping_add(1));

        Self {
            src_ip,
            dns_ip,
            src_port,
            client_seq: client_isn.wrapping_add(1),
            server_seq: seq.wrapping_add(1),
        }
    }

    pub fn query_aaaa_wire(
        &mut self,
        sw: &Switch,
        warden: &WardenNicHandle,
        txid: u16,
        name: &str,
    ) -> (Vec<u8>, DnsMessage) {
        let query = build_dns_query(txid, name, DNS_TYPE_AAAA);
        let mut framed = Vec::with_capacity(2 + query.len());
        framed.extend_from_slice(&(query.len() as u16).to_be_bytes());
        framed.extend_from_slice(&query);

        send_tcp_v6(
            warden,
            self.src_ip,
            self.dns_ip,
            self.src_port,
            53,
            self.client_seq,
            self.server_seq,
            tcp_flags::ACK | tcp_flags::PSH,
            &framed,
        );
        self.client_seq = self.client_seq.wrapping_add(framed.len() as u32);

        let reply = recv_tcp_frame(&[sw], warden, "TCP/53 DNS reply");
        assert!(verify_tcp_checksum(&reply.payload));
        let parsed = parse_ip_packet(&reply.payload).expect("valid IPv6 TCP/53 reply");
        assert_eq!(parsed.src_ip, IpAddr::V6(self.dns_ip));
        let TransportMeta::Tcp {
            src_port: 53,
            dst_port,
            seq,
            ack,
            payload_offset,
            payload_len,
            ..
        } = parsed.transport
        else {
            panic!("expected TCP/53 data reply");
        };
        assert_eq!(dst_port, self.src_port);
        assert_eq!(seq, self.server_seq);
        assert_eq!(ack, self.client_seq);
        assert!(
            payload_len >= 2,
            "TCP/53 reply must carry 2-byte length prefix"
        );
        self.server_seq = self.server_seq.wrapping_add(payload_len as u32);

        let tcp_payload = &reply.payload[payload_offset..payload_offset + payload_len];
        let wire_len = u16::from_be_bytes([tcp_payload[0], tcp_payload[1]]) as usize;
        assert_eq!(
            wire_len,
            tcp_payload.len() - 2,
            "TCP/53 2-byte length prefix must match DNS message length"
        );
        let wire = tcp_payload[2..].to_vec();
        let msg = DnsMessage::parse(&wire).expect("valid TCP/53 DNS wire reply");
        assert_eq!(msg.id, txid);
        (wire, msg)
    }

    pub fn close(mut self, sw: &Switch, warden: &WardenNicHandle) {
        send_tcp_v6(
            warden,
            self.src_ip,
            self.dns_ip,
            self.src_port,
            53,
            self.client_seq,
            self.server_seq,
            tcp_flags::FIN | tcp_flags::ACK,
            &[],
        );
        self.client_seq = self.client_seq.wrapping_add(1);
        let reply = recv_tcp_frame(&[sw], warden, "TCP/53 FIN-ACK");
        let parsed = parse_ip_packet(&reply.payload).expect("valid IPv6 TCP/53 FIN-ACK");
        let TransportMeta::Tcp {
            src_port: 53,
            dst_port,
            ack,
            flags,
            ..
        } = parsed.transport
        else {
            panic!("expected TCP/53 FIN-ACK");
        };
        assert_eq!(dst_port, self.src_port);
        assert_eq!(ack, self.client_seq);
        assert_ne!(flags & tcp_flags::FIN, 0);
        assert_ne!(flags & tcp_flags::ACK, 0);
    }
}
