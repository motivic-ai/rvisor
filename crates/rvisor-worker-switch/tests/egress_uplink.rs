#![forbid(unsafe_code)]

//! Internet egress through the host-socket uplink, end to end on loopback: a sandbox-side
//! `NetStack` with an egress port block, its shared-memory NIC and pump, the `Switch` with its
//! policy and DNS proxy, the uplink, and real host-kernel sockets on the far side.
//!
//! The sandbox dials `198.51.100.10`; an uplink redirect sends that to `127.0.0.1`, which the
//! uplink refuses otherwise.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Shutdown, SocketAddr as StdSocketAddr, TcpListener, TcpStream, UdpSocket,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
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
    DNS_CLASS_IN, DNS_TYPE_A, DnsMessage, DnsRecord, EgressBlock, EgressPolicy,
    HostSocketUplink, HostUplinkConfig, HostUplinkStats, InMemoryAliasDirectory,
    InMemoryLocationDirectory, IpCidr, MockUpstreamResolver, NicPort, RateLimits,
    SandboxRegistration, SharedMemNicPort, ShmNicError, Switch, SwitchConfig,
    SystemMonotonicClock, UdpTunnelTransport, UdpUpstreamResolver, UpstreamResolver,
    WardenNicDriver, WardenShmNicPump, build_dns_query, build_tls_client_hello,
};

const REGION: u16 = 1;
const PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 10);
/// What the sandbox dials to reach this host's loopback.
const DIALLED: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 10);
const DNS_PROXY: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 53);
const WAIT: Duration = Duration::from_secs(20);

const EAGAIN: i32 = 11;
const ECONNREFUSED: i32 = 111;
const SO_ERROR: i32 = 4;

fn dialled(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddrBytes::from_v4(DIALLED), port)
}

fn pattern(i: usize) -> u8 {
    (i.wrapping_mul(131).wrapping_add(i >> 13) & 0xff) as u8
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

// ============================================================================
// The sandbox side: a NetStack behind a shared-memory NIC pump
// ============================================================================

struct StackDriver {
    stack: Arc<NetStack>,
    epoch: Instant,
    pending_tx: Mutex<VecDeque<CapturedFrame>>,
}

impl StackDriver {
    fn now_us(&self) -> u64 {
        1_000_000 + self.epoch.elapsed().as_micros() as u64
    }
}

impl WardenNicDriver for StackDriver {
    fn process_rx_batch(&self, frames: &[(RingNicMeta, &[u8])]) {
        let batch: Vec<(NetNicMeta, &[u8])> = frames
            .iter()
            .map(|&(m, bytes)| (NetNicMeta::new(m.flags, m.gso_mss, m.payload_len), bytes))
            .collect();
        let _ = self.stack.process_rx_batch(&batch, self.now_us());
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(RingNicMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut sink, self.now_us());
        let mut pending = self.pending_tx.lock().unwrap();
        pending.extend(sink.frames);
        let mut emitted = 0;
        while let Some(frame) = pending.pop_front() {
            let m = frame.meta;
            if emit(RingNicMeta::new(m.flags, m.gso_mss, m.payload_len), &frame.bytes).is_err() {
                pending.push_front(frame);
                break;
            }
            emitted += 1;
        }
        emitted
    }

    fn poll_timers(&self) {
        let _ = self.stack.poll_timers(self.now_us());
    }

    fn next_timer_wait(&self) -> Option<Duration> {
        Some(Duration::from_millis(5))
    }
}

/// One sandbox: its stack, the pump that carries its frames, and blocking socket helpers.
struct Sandbox {
    job_id: JobId,
    stack: Arc<NetStack>,
    driver: Arc<StackDriver>,
    pump: WardenShmNicPump,
}

impl Sandbox {
    fn now_us(&self) -> u64 {
        self.driver.now_us()
    }

    fn try_connect(&self, remote: SocketAddr) -> Result<TcpSocketId, i32> {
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

    fn connect(&self, remote: SocketAddr) -> TcpSocketId {
        self.try_connect(remote).expect("sandbox connect")
    }

    /// Queue as much of `data` as the stack takes now.
    fn send_some(&self, sock: TcpSocketId, data: &[u8]) -> usize {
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

    fn send_all(&self, sock: TcpSocketId, data: &[u8]) {
        let mut sent = 0;
        wait_until("the sandbox's send", || {
            sent += self.send_some(sock, &data[sent..]);
            sent == data.len()
        });
    }

    /// `Some(0)` is end of stream, `None` nothing to read yet.
    fn recv_some(&self, sock: TcpSocketId, buf: &mut [u8]) -> Option<usize> {
        match self.stack.tcp_recv(sock, buf, false, self.now_us()) {
            Ok((n, _)) => {
                self.pump.wake_tx();
                Some(n)
            }
            Err(e) if e.0 == EAGAIN => None,
            Err(e) => panic!("sandbox recv: errno {}", e.0),
        }
    }

    fn recv_exact(&self, sock: TcpSocketId, len: usize) -> Vec<u8> {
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

    fn recv_to_end(&self, sock: TcpSocketId) -> Vec<u8> {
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

    fn shutdown_write(&self, sock: TcpSocketId) {
        self.stack
            .tcp_shutdown(sock, false, true, self.now_us())
            .unwrap();
        self.pump.wake_tx();
    }

    fn close(&self, sock: TcpSocketId) {
        let _ = self.stack.tcp_close(sock, self.now_us());
        self.pump.wake_tx();
    }

    fn udp_socket(&self) -> UdpSocketId {
        self.stack.udp_socket(AF_INET).unwrap()
    }

    fn udp_send(&self, sock: UdpSocketId, payload: &[u8], to: SocketAddr) {
        self.stack
            .udp_sendto(sock, payload, Some(to), self.now_us())
            .unwrap();
        self.pump.wake_tx();
    }

    fn udp_recv(&self, sock: UdpSocketId) -> (Vec<u8>, SocketAddr) {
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
    fn resolve(&self, name: &str) -> Vec<Ipv4Addr> {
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

struct World {
    switch: Arc<Switch>,
    uplink: Arc<HostSocketUplink>,
    stop: Arc<AtomicBool>,
    switch_loop: Option<JoinHandle<()>>,
    next_sequence: AtomicU64,
}

impl World {
    fn new(uplink: HostUplinkConfig, upstream: Arc<dyn UpstreamResolver>) -> Self {
        let transport =
            Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap());
        let switch = Arc::new(
            Switch::new(
                SwitchConfig::new(1, REGION, [0x5a; 32], [0xc3; 32]),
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
        let stop = Arc::new(AtomicBool::new(false));
        let (sw, stop_bg) = (Arc::clone(&switch), Arc::clone(&stop));
        let switch_loop = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                if sw.poll_once() == 0 {
                    thread::sleep(Duration::from_micros(200));
                }
            }
        });
        Self {
            switch,
            uplink,
            stop,
            switch_loop: Some(switch_loop),
            next_sequence: AtomicU64::new(1),
        }
    }

    /// Loopback reached by dialling [`DIALLED`], nothing else.
    fn with_loopback_redirect() -> Self {
        Self::new(redirect_to_loopback(), Arc::new(MockUpstreamResolver::new()))
    }

    /// Register a sandbox that owns ports 1024..1088 of [`PUBLIC_IP`].
    fn sandbox(&self, policy: EgressPolicy) -> Sandbox {
        let job_id = JobId::new(1, self.next_sequence.fetch_add(1, Ordering::Relaxed));
        let (port, warden_nic) = SharedMemNicPort::pair().unwrap();
        self.switch
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: 7,
                network_id: 70,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![EgressBlock {
                    region_id: REGION,
                    public_ipv4: PUBLIC_IP,
                    port_base: 1024,
                    port_len: 64,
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
        stack.add_egress_block(EgressPortBlock::new(REGION, PUBLIC_IP, 1024, 64));
        let driver = Arc::new(StackDriver {
            stack: Arc::clone(&stack),
            epoch: Instant::now(),
            pending_tx: Mutex::new(VecDeque::new()),
        });
        let pump = WardenShmNicPump::spawn_default(
            warden_nic,
            Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
        )
        .unwrap();
        Sandbox {
            job_id,
            stack,
            driver,
            pump,
        }
    }

    fn stats(&self) -> HostUplinkStats {
        self.uplink.stats()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.switch_loop.take() {
            let _ = h.join();
        }
    }
}

fn redirect_to_loopback() -> HostUplinkConfig {
    HostUplinkConfig {
        redirects: vec![(IpAddr::V4(DIALLED), IpAddr::V4(Ipv4Addr::LOCALHOST))],
        ..HostUplinkConfig::default()
    }
}

fn allow_dialled() -> EgressPolicy {
    EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(198, 51, 100, 0), 24)])
}

fn host_listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let mut conn = None;
    wait_until("the host listener's accept", || {
        conn = listener.accept().ok();
        conn.is_some()
    });
    let (conn, peer) = conn.unwrap();
    assert!(peer.ip().is_loopback(), "host sees a host-originated flow");
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(WAIT)).unwrap();
    conn.set_write_timeout(Some(WAIT)).unwrap();
    conn
}

// ============================================================================
// TCP
// ============================================================================

#[test]
fn tcp_exchange_half_close_and_clean_close_with_a_host_listener() {
    let world = World::with_loopback_redirect();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let server = thread::spawn(move || {
        let mut conn = accept(&listener);
        let mut hello = [0u8; 5];
        conn.read_exact(&mut hello).unwrap();
        conn.write_all(b"welcome").unwrap();
        // The sandbox half-closes; everything it sent before must still arrive, then EOF.
        let mut rest = Vec::new();
        conn.read_to_end(&mut rest).unwrap();
        // The host's direction is still open after the sandbox's FIN.
        conn.write_all(b"after your fin").unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        (hello, rest)
    });

    let sock = sandbox.connect(dialled(port));
    assert_eq!(sandbox.stack.tcp_getpeername(sock).unwrap(), dialled(port));
    sandbox.send_all(sock, b"hello");
    assert_eq!(sandbox.recv_exact(sock, 7), b"welcome");
    sandbox.send_all(sock, b"last words");
    sandbox.shutdown_write(sock);
    assert_eq!(sandbox.recv_to_end(sock), b"after your fin");
    sandbox.close(sock);

    let (hello, rest) = server.join().unwrap();
    assert_eq!(&hello, b"hello");
    assert_eq!(rest, b"last words");
    wait_until("the uplink to release the flow", || {
        world.stats().tcp_open == 0
    });
    let stats = world.stats();
    assert_eq!(stats.tcp_opened, 1);
    assert_eq!(stats.connect_failed, 0);
    assert!(world.switch.stats().egress_uplink_frames > 0);
    assert!(world.switch.stats().egress_return_frames > 0);
}

#[test]
fn a_host_close_reaches_the_sandbox_as_end_of_stream_and_a_reset_as_an_error() {
    let world = World::with_loopback_redirect();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    conn.write_all(b"bye").unwrap();
    drop(conn);
    assert_eq!(sandbox.recv_to_end(sock), b"bye");
    sandbox.close(sock);

    let sock = sandbox.connect(dialled(port));
    let conn = accept(&listener);
    socket2::SockRef::from(&conn)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(conn);
    let mut buf = [0u8; 16];
    let mut errno = 0;
    wait_until("the host's reset to reach the sandbox", || {
        match sandbox.stack.tcp_recv(sock, &mut buf, false, sandbox.now_us()) {
            Err(e) if e.0 != EAGAIN => errno = e.0,
            _ => {}
        }
        errno != 0
    });
    assert_eq!(errno, 104, "ECONNRESET");
    wait_until("the uplink to release both flows", || {
        world.stats().tcp_open == 0
    });
}

#[test]
fn a_sandbox_reset_resets_the_host_connection() {
    let world = World::with_loopback_redirect();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    let mut linger = [0u8; 8];
    linger[..4].copy_from_slice(&1i32.to_ne_bytes());
    sandbox
        .stack
        .tcp_setsockopt(sock, SOL_SOCKET, 13, &linger, sandbox.now_us())
        .unwrap();
    sandbox.close(sock);

    let mut buf = [0u8; 16];
    let err = conn.read(&mut buf).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    wait_until("the uplink to release the flow", || {
        world.stats().tcp_open == 0
    });
}

#[test]
fn a_refused_port_is_a_reset_to_the_sandbox_not_an_accepted_connection() {
    let world = World::with_loopback_redirect();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();
    drop(listener);

    assert_eq!(sandbox.try_connect(dialled(port)), Err(ECONNREFUSED));
    let stats = world.stats();
    assert_eq!(stats.connect_failed, 1);
    assert_eq!(stats.tcp_open, 0);
}

#[test]
fn bulk_both_ways_holds_backpressure_against_a_slow_reader() {
    const TOTAL: usize = 32 << 20;
    // What may sit between a stalled reader and the writer: both stacks' windows, one chunk in
    // the gateway, and the host kernel's two socket buffers. Far below TOTAL.
    const HELD_BOUND: usize = 24 << 20;
    // Of that, what the gateway itself may hold: its stack's 1 MiB window plus what the
    // sandbox's stack has queued but not yet had acknowledged.
    const GATEWAY_BOUND: u64 = 8 << 20;
    const STALL: Duration = Duration::from_millis(400);

    let world = World::with_loopback_redirect();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    // Upload: the host does not read during the stall.
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let mut conn = accept(&listener);
        go_rx.recv().unwrap();
        let mut buf = vec![0u8; 256 << 10];
        let mut got = 0usize;
        while got < TOTAL {
            let n = conn.read(&mut buf).unwrap();
            assert!(n > 0, "end of stream after {got} bytes");
            for (i, &b) in buf[..n].iter().enumerate() {
                assert_eq!(b, pattern((got + i) % (1 << 20)), "upload byte {}", got + i);
            }
            got += n;
        }
        // Download: write everything; the sandbox stalls its reads.
        let chunk: Vec<u8> = (0..1 << 20).map(pattern).collect();
        let written = Arc::new(AtomicU64::new(0));
        let mut sent = 0usize;
        while sent < TOTAL {
            let off = sent % chunk.len();
            let n = conn.write(&chunk[off..]).unwrap();
            sent += n;
            written.store(sent as u64, Ordering::Relaxed);
        }
        conn.shutdown(Shutdown::Write).unwrap();
        let mut end = [0u8; 1];
        assert_eq!(conn.read(&mut end).unwrap(), 0);
    });

    let sock = sandbox.connect(dialled(port));
    let data: Vec<u8> = (0..1 << 20).map(pattern).collect();
    let mut sent = 0usize;
    let stall_end = Instant::now() + STALL;
    while Instant::now() < stall_end {
        let off = sent % data.len();
        let n = sandbox.send_some(sock, &data[off..]);
        sent += n;
        if n == 0 {
            thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(sent < HELD_BOUND, "accepted {sent} bytes from a writer whose reader is stalled");
    let to_host = world.stats().bytes_to_host;
    assert!(
        sent as u64 - to_host < GATEWAY_BOUND,
        "the uplink holds {} bytes it could not write",
        sent as u64 - to_host
    );
    go_tx.send(()).unwrap();
    while sent < TOTAL {
        let off = sent % data.len();
        let end = data.len().min(off + TOTAL - sent);
        let n = sandbox.send_some(sock, &data[off..end]);
        sent += n;
        if n == 0 {
            thread::sleep(Duration::from_micros(200));
        }
    }

    // Download with the sandbox not reading: the uplink must stop reading the host socket.
    thread::sleep(STALL);
    let before = world.stats().bytes_to_sandbox;
    assert!(
        before < GATEWAY_BOUND,
        "the uplink pushed {before} bytes at a sandbox that reads nothing"
    );
    let mut buf = vec![0u8; 256 << 10];
    let mut got = 0usize;
    let mut eof = false;
    wait_until("the download", || {
        match sandbox.recv_some(sock, &mut buf) {
            Some(0) => eof = true,
            Some(n) => {
                for (i, &b) in buf[..n].iter().enumerate() {
                    assert_eq!(b, pattern((got + i) % (1 << 20)), "download byte {}", got + i);
                }
                got += n;
            }
            None => {}
        }
        eof
    });
    assert_eq!(got, TOTAL);
    sandbox.close(sock);
    server.join().unwrap();

    let stats = world.stats();
    assert_eq!(stats.bytes_to_host, TOTAL as u64);
    assert_eq!(stats.bytes_to_sandbox, TOTAL as u64);
    assert_eq!(stats.inbox_drops, 0);
}

// ============================================================================
// The confused deputy
// ============================================================================

#[test]
fn destinations_the_switch_policy_allows_are_still_refused_by_the_uplink() {
    // No redirect and no allow list: only public unicast addresses are reachable.
    let world = World::new(
        HostUplinkConfig::default(),
        Arc::new(MockUpstreamResolver::new()),
    );
    // A policy as wide as a tenant can write, with explicit overrides of the switch's own
    // metadata and link-local guard.
    let sandbox = world.sandbox(EgressPolicy::allow_cidrs([
        IpCidr::v4(Ipv4Addr::new(169, 254, 169, 254), 32),
        IpCidr::v4(Ipv4Addr::new(10, 0, 0, 0), 8),
        IpCidr::v4(Ipv4Addr::new(100, 64, 0, 0), 10),
        IpCidr::v4(Ipv4Addr::new(172, 16, 0, 0), 12),
        IpCidr::v4(Ipv4Addr::new(192, 168, 0, 0), 16),
        IpCidr::v4(Ipv4Addr::new(240, 0, 0, 0), 4),
    ]));
    let (_listener, port) = host_listener();

    let refused = [
        [169, 254, 169, 254],
        [10, 1, 2, 3],
        [100, 64, 9, 9],
        [172, 16, 0, 1],
        [192, 168, 1, 1],
        [240, 0, 0, 1],
    ];
    for (i, [a, b, c, d]) in refused.into_iter().enumerate() {
        let dst = SocketAddr::v4(a, b, c, d, port);
        assert_eq!(sandbox.try_connect(dst), Err(ECONNREFUSED), "{dst:?}");
        assert_eq!(world.stats().refused_destination, i as u64 + 1, "{dst:?}");
    }

    let udp = sandbox.udp_socket();
    sandbox.udp_send(udp, b"metadata?", SocketAddr::v4(169, 254, 169, 254, 80));
    wait_until("the uplink to refuse the datagram", || {
        world.stats().refused_destination == refused.len() as u64 + 1
    });
    let stats = world.stats();
    assert_eq!(stats.tcp_opened, 0);
    assert_eq!(stats.bytes_to_host, 0);
}

#[test]
fn an_allow_entry_admits_exactly_its_range() {
    let world = World::new(
        HostUplinkConfig {
            allow: vec![IpCidr::v4(Ipv4Addr::new(10, 77, 0, 0), 16)],
            ..HostUplinkConfig::default()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let sandbox = world.sandbox(EgressPolicy::allow_cidrs([IpCidr::v4(
        Ipv4Addr::new(10, 0, 0, 0),
        8,
    )]));

    // Admitted, so the uplink tries a host connect (which goes nowhere on this host).
    let udp = sandbox.udp_socket();
    sandbox.udp_send(udp, b"x", SocketAddr::v4(10, 77, 1, 1, 9));
    wait_until("the admitted datagram", || world.stats().udp_opened == 1);
    assert_eq!(world.stats().refused_destination, 0);

    assert_eq!(
        sandbox.try_connect(SocketAddr::v4(10, 78, 1, 1, 9)),
        Err(ECONNREFUSED)
    );
    assert_eq!(world.stats().refused_destination, 1);
}

#[test]
fn the_switch_policy_still_runs_first() {
    let world = World::with_loopback_redirect();
    let sandbox = world.sandbox(EgressPolicy::deny_all());
    let (_listener, port) = host_listener();

    let sock = sandbox.stack.tcp_socket(AF_INET).unwrap();
    let _ = sandbox
        .stack
        .tcp_connect(sock, dialled(port), sandbox.now_us());
    sandbox.pump.wake_tx();
    wait_until("the switch to drop the SYN", || {
        world.switch.stats().egress_policy_drops > 0
    });
    assert_eq!(world.switch.stats().egress_uplink_frames, 0);
    assert_eq!(world.stats().tcp_opened, 0);
}

// ============================================================================
// UDP
// ============================================================================

#[test]
fn udp_datagrams_both_ways_with_a_host_socket() {
    let world = World::with_loopback_redirect();
    let sandbox = world.sandbox(allow_dialled());
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    host.set_read_timeout(Some(WAIT)).unwrap();
    let port = host.local_addr().unwrap().port();

    let sock = sandbox.udp_socket();
    let mut uplink_addr: Option<StdSocketAddr> = None;
    for round in 0..8u8 {
        let payload = vec![round; 100 + 150 * round as usize];
        sandbox.udp_send(sock, &payload, dialled(port));
        let mut buf = [0u8; 2048];
        let (n, from) = host.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &payload[..]);
        assert!(from.ip().is_loopback());
        assert_eq!(*uplink_addr.get_or_insert(from), from, "one host socket per source port");

        let mut reply = payload.clone();
        reply.reverse();
        reply.push(0xee);
        host.send_to(&reply, from).unwrap();
        let (got, got_from) = sandbox.udp_recv(sock);
        assert_eq!(got, reply);
        assert_eq!(got_from, dialled(port), "the reply comes from the address dialled");
    }

    // A datagram from an address the sandbox never sent to is not forwarded.
    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    stranger.send_to(b"unsolicited", uplink_addr.unwrap()).unwrap();
    host.send_to(b"marker", uplink_addr.unwrap()).unwrap();
    assert_eq!(sandbox.udp_recv(sock).0, b"marker");

    let stats = world.stats();
    assert_eq!(stats.udp_opened, 1);
    assert_eq!(stats.udp_open, 1);
}

#[test]
fn an_idle_udp_socket_is_closed() {
    let world = World::new(
        HostUplinkConfig {
            udp_idle_timeout: Duration::from_millis(50),
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let sandbox = world.sandbox(allow_dialled());
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = host.local_addr().unwrap().port();

    let sock = sandbox.udp_socket();
    sandbox.udp_send(sock, b"once", dialled(port));
    wait_until("the uplink's UDP socket", || world.stats().udp_open == 1);
    wait_until("the idle sweep", || world.stats().udp_open == 0);
    wait_until("the sandbox's stack to be dropped", || {
        world.stats().sandboxes == 0
    });
}

// ============================================================================
// Names
// ============================================================================

/// A resolver on loopback that answers A queries from a fixed table.
fn stub_resolver(records: &[(&str, Ipv4Addr)]) -> (StdSocketAddr, Arc<AtomicBool>) {
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    let addr = sock.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let records: Vec<(String, Ipv4Addr)> =
        records.iter().map(|&(n, ip)| (n.to_owned(), ip)).collect();
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while !stop_bg.load(Ordering::Acquire) {
            let Ok((n, from)) = sock.recv_from(&mut buf) else {
                continue;
            };
            let Ok(mut msg) = DnsMessage::parse(&buf[..n]) else {
                continue;
            };
            msg.flags = 0x8180;
            msg.additional.clear();
            let question = msg.questions[0].clone();
            msg.answers = records
                .iter()
                .filter(|(name, _)| *name == question.name && question.qtype == DNS_TYPE_A)
                .map(|(name, ip)| DnsRecord {
                    name: name.clone(),
                    rtype: DNS_TYPE_A,
                    rclass: DNS_CLASS_IN,
                    ttl: 60,
                    rdata: ip.octets().to_vec(),
                })
                .collect();
            let _ = sock.send_to(&msg.encode(), from);
        }
    });
    (addr, stop)
}

#[test]
fn a_name_resolved_through_the_dns_proxy_is_reachable_under_a_domain_only_policy() {
    const NAME: &str = "files.example.test";
    const PRIVATE_NAME: &str = "rebound.example.test";
    let (resolver, stop_resolver) = stub_resolver(&[
        (NAME, DIALLED),
        // A name the tenant may reach whose answer points into a private range.
        (PRIVATE_NAME, Ipv4Addr::new(10, 9, 9, 9)),
    ]);
    let world = World::new(
        redirect_to_loopback(),
        Arc::new(UdpUpstreamResolver::new(resolver, Duration::from_secs(5))),
    );
    let sandbox = world.sandbox(EgressPolicy::allow_domains([NAME, PRIVATE_NAME]));
    let (listener, port) = host_listener();

    // Before the name is resolved its address is not reachable.
    let sock = sandbox.stack.tcp_socket(AF_INET).unwrap();
    let _ = sandbox
        .stack
        .tcp_connect(sock, dialled(port), sandbox.now_us());
    sandbox.pump.wake_tx();
    wait_until("the switch to drop the unlearned destination", || {
        world.switch.stats().egress_policy_drops > 0
    });
    sandbox.close(sock);
    assert_eq!(world.stats().tcp_opened, 0);

    let addrs = sandbox.resolve(NAME);
    assert_eq!(addrs, [DIALLED]);
    let learned = SocketAddr::new(IpAddrBytes::from_v4(addrs[0]), port);

    let server = thread::spawn(move || {
        let mut conn = accept(&listener);
        let mut first = [0u8; 5];
        conn.read_exact(&mut first).unwrap();
        conn.write_all(b"server hello").unwrap();
        first
    });
    let hello = build_tls_client_hello(NAME, 0);
    let sock = sandbox.connect(learned);
    sandbox.send_all(sock, &hello);
    assert_eq!(sandbox.recv_exact(sock, 12), b"server hello");
    assert_eq!(server.join().unwrap(), hello[..5]);
    sandbox.close(sock);

    // The proxy hands the private answer to the sandbox and the policy learns it, but the
    // uplink judges the address it is asked to connect to.
    let addrs = sandbox.resolve(PRIVATE_NAME);
    assert_eq!(addrs, [Ipv4Addr::new(10, 9, 9, 9)]);
    let private = SocketAddr::new(IpAddrBytes::from_v4(addrs[0]), port);
    assert_eq!(sandbox.try_connect(private), Err(ECONNREFUSED));
    assert_eq!(world.stats().refused_destination, 1);
    assert_eq!(world.stats().tcp_opened, 1);
    stop_resolver.store(true, Ordering::Release);
}

// ============================================================================
// Bounds
// ============================================================================

#[test]
fn flows_are_capped_per_sandbox_and_released_when_the_sandbox_goes() {
    let world = World::new(
        HostUplinkConfig {
            max_flows_per_sandbox: 2,
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let sandbox = world.sandbox(allow_dialled());
    let other = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let first = sandbox.connect(dialled(port));
    let _second = sandbox.connect(dialled(port));
    assert_eq!(sandbox.try_connect(dialled(port)), Err(ECONNREFUSED));
    assert_eq!(world.stats().refused_capacity, 1);

    // Another sandbox is not affected by this one's cap.
    let theirs = other.connect(dialled(port));
    assert_eq!(world.stats().tcp_open, 3);

    // Closing one makes room.
    sandbox.close(first);
    drop(accept(&listener));
    wait_until("the closed flow to be released", || {
        world.stats().tcp_open == 2
    });
    let _third = sandbox.connect(dialled(port));

    // Unregistering a sandbox resets what it still held on the host.
    let mut held = Vec::new();
    for _ in 0..3 {
        held.push(accept(&listener));
    }
    world.switch.unregister_sandbox(sandbox.job_id).unwrap();
    wait_until("the removed sandbox's flows to be released", || {
        world.stats().tcp_open == 1
    });
    let mut closed = 0;
    for conn in &mut held {
        conn.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut buf = [0u8; 1];
        match conn.read(&mut buf) {
            Ok(0) => closed += 1,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => closed += 1,
            _ => {}
        }
    }
    assert_eq!(closed, 2, "the removed sandbox's two host connections ended");
    other.send_all(theirs, b"still here");
}

#[test]
fn sandboxes_with_the_same_port_block_keep_their_own_flows() {
    let world = World::with_loopback_redirect();
    // Both own PUBLIC_IP:1024..1088 and both stacks pick the same first port, so the two flows
    // have the same addresses and ports on the wire.
    let a = world.sandbox(allow_dialled());
    let b = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock_a = a.connect(dialled(port));
    let mut host_a = accept(&listener);
    let sock_b = b.connect(dialled(port));
    let mut host_b = accept(&listener);

    a.send_all(sock_a, b"from a");
    b.send_all(sock_b, b"from b");
    let mut buf = [0u8; 6];
    host_a.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"from a");
    host_b.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"from b");

    host_a.write_all(b"to a").unwrap();
    host_b.write_all(b"to b").unwrap();
    assert_eq!(a.recv_exact(sock_a, 4), b"to a");
    assert_eq!(b.recv_exact(sock_b, 4), b"to b");
}

#[test]
fn an_idle_uplink_does_not_wake() {
    let world = World::with_loopback_redirect();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    sandbox.send_all(sock, b"ping");
    let mut buf = [0u8; 4];
    conn.read_exact(&mut buf).unwrap();

    // An established connection with nothing to say: the loop waits on its sockets.
    thread::sleep(Duration::from_millis(300));
    let before = world.stats().loop_passes;
    thread::sleep(Duration::from_millis(1000));
    let passes = world.stats().loop_passes - before;
    assert!(passes <= 2, "{passes} loop passes in an idle second");
}
