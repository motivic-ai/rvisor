#![forbid(unsafe_code)]

//! Wake sources of the event-driven [`Switch::run`] loop. Each test idles the loop first, so it
//! fails if the wake source it exercises is not in the epoll set (the loop has no fallback timer
//! while every port and the tunnel have a wake fd).

#[path = "support/fd_limit.rs"]
mod fd_limit;

use std::net::{Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort,
    LocationEntry, MESH_ID_BIT, ManualClock, MeshSet, MockUpstreamResolver, NicFrame, NicPort,
    NonceGenerator, RateLimits, SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig,
    TunnelError, TunnelFlags, TunnelHeader, TunnelMessageType, TunnelTransport, UdpTunnelTransport,
    WardenShmNicHandle, build_ipv6_udp_packet, decode_tunnel_datagram, encode_tunnel_datagram,
};

const RECV_TIMEOUT: Duration = Duration::from_secs(2);
const NETWORK: u64 = 42;

struct Cluster {
    locations: Arc<InMemoryLocationDirectory>,
}

impl Cluster {
    fn new() -> Self {
        Self {
            locations: Arc::new(InMemoryLocationDirectory::new()),
        }
    }

    fn switch(&self, worker_id: u64) -> Arc<Switch> {
        self.switch_with(SwitchConfig::new(worker_id, 1, [0x5A; 32], [0xC3; 32]))
    }

    fn switch_with(&self, cfg: SwitchConfig) -> Arc<Switch> {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        self.switch_on(cfg, Arc::new(UdpTunnelTransport::bind(addr).expect("bind")))
    }

    fn switch_on(&self, cfg: SwitchConfig, transport: Arc<dyn TunnelTransport>) -> Arc<Switch> {
        Arc::new(
            Switch::new(
                cfg,
                transport,
                Arc::clone(&self.locations) as _,
                Arc::new(InMemoryAliasDirectory::new()),
                Arc::new(MockUpstreamResolver::new()),
                Arc::new(ManualClock::new(10_000)),
                None,
            )
            .expect("Switch::new"),
        )
    }

    fn register(&self, sw: &Switch, job_id: JobId, nic: Arc<dyn NicPort>) -> Ipv6Addr {
        let ip = sw
            .register_sandbox(registration(job_id, nic))
            .expect("register");
        self.locations.upsert(LocationEntry {
            job_id,
            worker_id: sw.worker_id(),
            worker_addr: sw.local_tunnel_addr(),
            region_id: sw.region_id(),
            epoch: PlacementEpoch(1),
            tenant_id: 1,
            environment_id: 0,
            network_id: NETWORK,
            mesh_ids: MeshSet::EMPTY,
        });
        ip
    }
}

fn registration(job_id: JobId, nic: Arc<dyn NicPort>) -> SandboxRegistration {
    SandboxRegistration {
        job_id,
        tenant_id: 1,
        network_id: NETWORK,
        epoch: PlacementEpoch(1),
        lease_deadline_ms: u64::MAX,
        egress_blocks: vec![],
        dedicated_ingress_ips: vec![],
        egress_policy: EgressPolicy::deny_all(),
        rate_limits: RateLimits::UNLIMITED,
        nic,
        imported_state: None,
    }
}

fn shm_pair() -> (Arc<SharedMemNicPort>, WardenShmNicHandle) {
    fd_limit::raise_open_file_limit();
    let (port, warden) = SharedMemNicPort::pair().expect("shm pair");
    (Arc::new(port), warden)
}

fn ping(src: Ipv6Addr, dst: Ipv6Addr, n: u32) -> NicFrame {
    NicFrame::new_ip(build_ipv6_udp_packet(
        src,
        dst,
        40_000,
        50_000,
        &n.to_le_bytes(),
    ))
}

fn ping_index(frame: &NicFrame) -> u32 {
    let p = &frame.payload;
    u32::from_le_bytes(p[p.len() - 4..].try_into().unwrap())
}

fn recv(warden: &mut WardenShmNicHandle) -> NicFrame {
    warden
        .recv_blocking(Some(RECV_TIMEOUT))
        .expect("frame forwarded by the switch loop")
}

/// Runs [`Switch::run`] on its own thread; stops and joins on drop.
struct Running {
    sw: Arc<Switch>,
    done: mpsc::Receiver<()>,
    handle: Option<JoinHandle<()>>,
}

impl Running {
    fn start(sw: &Arc<Switch>) -> Self {
        let bg = Arc::clone(sw);
        let (done_tx, done) = mpsc::channel();
        let handle = thread::spawn(move || {
            bg.run();
            let _ = done_tx.send(());
        });
        Self {
            sw: Arc::clone(sw),
            done,
            handle: Some(handle),
        }
    }

    /// Stops the loop; `false` if [`Switch::stop`] alone did not wake it.
    fn stop(&mut self) -> bool {
        self.sw.stop();
        let stopped = self.done.recv_timeout(RECV_TIMEOUT).is_ok();
        if !stopped {
            // Registration also wakes the loop, so the thread can still be joined.
            let (port, _w) = shm_pair();
            let _ = self
                .sw
                .register_sandbox(registration(JobId::new(u16::MAX, 0), port));
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        stopped
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.stop();
        }
    }
}

/// Waits until the loop stops making passes, i.e. it is blocked in epoll with no timeout.
fn settle(sw: &Switch) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut last = sw.stats().loop_passes;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
        let now = sw.stats().loop_passes;
        if now == last {
            return true;
        }
        last = now;
    }
    false
}

#[test]
fn ring_wakeup_forwards_in_order_after_idle() {
    let c = Cluster::new();
    let sw = c.switch(1);
    let (port_a, mut a) = shm_pair();
    let (port_b, mut b) = shm_pair();
    let ip_a = c.register(&sw, JobId::new(1, 1), port_a);
    let ip_b = c.register(&sw, JobId::new(1, 2), port_b);
    let _run = Running::start(&sw);
    assert!(settle(&sw), "loop never went idle");

    for n in 0..200 {
        a.tx_send(&ping(ip_a, ip_b, n)).expect("tx_send");
    }
    for n in 0..200 {
        assert_eq!(ping_index(&recv(&mut b)), n, "forwarding order");
    }
    assert!(settle(&sw), "loop kept running after the burst");
}

#[test]
fn idle_loop_with_100_sandboxes_makes_no_passes() {
    let c = Cluster::new();
    let sw = c.switch(1);
    let wardens: Vec<_> = (0..100)
        .map(|i| {
            let (port, warden) = shm_pair();
            c.register(&sw, JobId::new(2, i), port);
            warden
        })
        .collect();
    let _run = Running::start(&sw);
    assert!(settle(&sw), "loop never went idle");
    let before = sw.stats().loop_passes;
    thread::sleep(Duration::from_millis(300));
    assert_eq!(sw.stats().loop_passes, before, "idle loop woke up");
    drop(wardens);
}

#[test]
fn tunnel_wakeup_delivers_across_workers() {
    let c = Cluster::new();
    let sw1 = c.switch(1);
    let sw2 = c.switch(2);
    let (port_a, mut a) = shm_pair();
    let (port_b, mut b) = shm_pair();
    let ip_a = c.register(&sw1, JobId::new(3, 1), port_a);
    let ip_b = c.register(&sw2, JobId::new(3, 2), port_b);
    let _r1 = Running::start(&sw1);
    let _r2 = Running::start(&sw2);
    assert!(settle(&sw1) && settle(&sw2), "loops never went idle");

    a.tx_send(&ping(ip_a, ip_b, 7)).expect("tx_send");
    assert_eq!(ping_index(&recv(&mut b)), 7);
    b.tx_send(&ping(ip_b, ip_a, 8)).expect("tx_send");
    assert_eq!(ping_index(&recv(&mut a)), 8);
    assert!(sw2.stats().tunnel_rx_datagrams >= 1);
    assert!(sw1.stats().tunnel_rx_datagrams >= 1);
}

#[test]
fn registration_wakes_idle_loop_and_drains_queued_frames() {
    let c = Cluster::new();
    let sw = c.switch(1);
    let _run = Running::start(&sw);
    assert!(settle(&sw), "loop never went idle");

    let (id_a, id_b) = (JobId::new(4, 1), JobId::new(4, 2));
    let (port_a, mut a) = shm_pair();
    let (port_b, mut b) = shm_pair();
    let ip_a = sw.address_config().sandbox_ipv6(id_a);
    let ip_b = c.register(&sw, id_b, port_b);
    a.tx_send(&ping(ip_a, ip_b, 1)).expect("tx_send");
    assert!(settle(&sw), "loop never went idle");
    c.register(&sw, id_a, port_a);
    assert_eq!(ping_index(&recv(&mut b)), 1);
}

#[test]
fn stop_wakes_blocked_loop() {
    let c = Cluster::new();
    let sw = c.switch(1);
    let (port, _warden) = shm_pair();
    c.register(&sw, JobId::new(5, 1), port);
    let mut run = Running::start(&sw);
    assert!(settle(&sw), "loop never went idle");
    assert!(run.stop(), "stop did not wake the loop");
}

#[test]
fn reregistered_port_and_moved_in_sandbox_are_woken() {
    let c = Cluster::new();
    let sw = c.switch(1);
    let (id_a, id_b, id_m) = (JobId::new(6, 1), JobId::new(6, 2), JobId::new(6, 3));
    let (port_a, mut a) = shm_pair();
    let (port_b, mut b) = shm_pair();
    let ip_a = c.register(&sw, id_a, Arc::clone(&port_a) as _);
    let ip_b = c.register(&sw, id_b, port_b);
    let _run = Running::start(&sw);

    sw.unregister_sandbox(id_a).expect("unregister");
    c.register(&sw, id_a, port_a);
    assert!(settle(&sw), "loop never went idle");
    a.tx_send(&ping(ip_a, ip_b, 1)).expect("tx_send");
    assert_eq!(ping_index(&recv(&mut b)), 1);

    let (port_m, mut m) = shm_pair();
    sw.prepare_move_in(id_m, PlacementEpoch(2), NETWORK, 0, MeshSet::EMPTY, None)
        .expect("prepare_move_in");
    let mut reg = registration(id_m, port_m);
    reg.epoch = PlacementEpoch(2);
    let ip_m = sw.attach_moved_sandbox(reg).expect("attach").sandbox_ipv6;
    assert!(settle(&sw), "loop never went idle");
    m.tx_send(&ping(ip_m, ip_b, 2)).expect("tx_send");
    assert_eq!(ping_index(&recv(&mut b)), 2);
}

#[test]
fn closed_ring_is_parked_not_spun() {
    let c = Cluster::new();
    let sw = c.switch(1);
    let (port, warden) = shm_pair();
    c.register(&sw, JobId::new(7, 1), port);
    let _run = Running::start(&sw);
    assert!(settle(&sw), "loop never went idle");
    drop(warden);
    assert!(settle(&sw), "loop spins on a closed ring");
}

#[test]
fn port_without_wake_fd_is_polled() {
    let c = Cluster::new();
    let sw = c.switch(1);
    let (port_a, a) = InMemoryNicPort::pair(64);
    let (port_b, b) = InMemoryNicPort::pair(64);
    let ip_a = c.register(&sw, JobId::new(8, 1), Arc::new(port_a));
    let ip_b = c.register(&sw, JobId::new(8, 2), Arc::new(port_b));
    let _run = Running::start(&sw);
    thread::sleep(Duration::from_millis(20));
    a.tx_send(ping(ip_a, ip_b, 3)).expect("tx_send");
    let deadline = Instant::now() + RECV_TIMEOUT;
    let mut got = Vec::new();
    while got.is_empty() && Instant::now() < deadline {
        b.rx_recv_batch(&mut got, 1);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(got.len(), 1, "polled port never served");
    assert_eq!(ping_index(&got[0]), 3);
}

#[test]
fn duplicate_registration_is_rejected_and_loop_survives() {
    let c = Cluster::new();
    let sw = c.switch(1);
    let (id_a, id_b, id_j) = (JobId::new(9, 1), JobId::new(9, 2), JobId::new(9, 3));
    let (port_a, mut a) = shm_pair();
    let (port_b, mut b) = shm_pair();
    let ip_a = c.register(&sw, id_a, port_a);
    let ip_b = c.register(&sw, id_b, port_b);
    let _run = Running::start(&sw);

    // The reviewer's sequence: before the fix the second port replaced the first without
    // deregistering it, and the first warden's close signal hit a stale token.
    sw.prepare_move_in(id_j, PlacementEpoch(2), NETWORK, 0, MeshSet::EMPTY, None)
        .expect("prepare_move_in");
    let (port_1, warden_1) = shm_pair();
    assert!(
        sw.register_sandbox(registration(id_j, Arc::clone(&port_1) as _))
            .is_err(),
        "register over a prepared move-in"
    );
    let (port_2, _warden_2) = shm_pair();
    let mut reg = registration(id_j, port_2);
    reg.epoch = PlacementEpoch(2);
    sw.attach_moved_sandbox(reg).expect("attach");
    let (port_3, _warden_3) = shm_pair();
    let mut again = registration(id_j, port_3);
    again.epoch = PlacementEpoch(2);
    assert!(
        sw.attach_moved_sandbox(again).is_err(),
        "attach over a live sandbox"
    );
    sw.unregister_sandbox(id_j).expect("unregister");
    drop(warden_1);
    drop(port_1);

    assert!(settle(&sw), "loop never went idle");
    a.tx_send(&ping(ip_a, ip_b, 4)).expect("tx_send");
    assert_eq!(ping_index(&recv(&mut b)), 4);
    assert_eq!(sw.registered_sandbox_count(), 2);
}

#[test]
fn polled_port_full_batch_is_drained_without_waiting() {
    let c = Cluster::new();
    let mut cfg = SwitchConfig::new(1, 1, [0x5A; 32], [0xC3; 32]);
    cfg.tx_batch_size = 1;
    let sw = c.switch_with(cfg);
    let (port_a, a) = InMemoryNicPort::pair(512);
    let (port_b, b) = InMemoryNicPort::pair(512);
    let ip_a = c.register(&sw, JobId::new(10, 1), Arc::new(port_a));
    let ip_b = c.register(&sw, JobId::new(10, 2), Arc::new(port_b));
    const FRAMES: u32 = 200;
    for n in 0..FRAMES {
        a.tx_send(ping(ip_a, ip_b, n)).expect("tx_send");
    }
    // One frame per pass. The loop exposes nothing that tells a pass which waited in epoll
    // from one that did not, so the check is on time. The bug it guards waits the 1 ms
    // polled-port interval (`POLLED_PORT_INTERVAL`) after every pass, so it can never take less
    // than FRAMES ms, and a loaded host only makes it slower. The bound sits just below that
    // floor, the loosest that still catches it: a correct loop took up to 108 ms on a host
    // with a load average above 100.
    let bound = Duration::from_millis(u64::from(FRAMES)) * 9 / 10;
    let t0 = Instant::now();
    let _run = Running::start(&sw);
    let mut got = Vec::new();
    while got.len() < FRAMES as usize && t0.elapsed() < RECV_TIMEOUT {
        b.rx_recv_batch(&mut got, FRAMES as usize);
        thread::yield_now();
    }
    let elapsed = t0.elapsed();
    assert_eq!(got.len(), FRAMES as usize, "polled port not drained");
    assert!(
        elapsed < bound,
        "polled port drained one batch per interval: {elapsed:?}"
    );
}

/// UDP transport that can inject receive errors and refuse single or batched sends on demand.
struct FlakyTransport {
    inner: UdpTunnelTransport,
    fail: AtomicBool,
    /// Number of upcoming `send_to` calls to fail with `WouldBlock`.
    fail_send_to: AtomicUsize,
    /// If not `usize::MAX`, the next `send_segments` call sends only this many datagrams and
    /// refuses the rest.
    next_batch_limit: AtomicUsize,
    /// Total datagrams handed to `send_to` and `send_segments`.
    handed_tx: AtomicU64,
}

impl FlakyTransport {
    fn new() -> Self {
        Self {
            inner: UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind"),
            fail: AtomicBool::new(false),
            fail_send_to: AtomicUsize::new(0),
            next_batch_limit: AtomicUsize::new(usize::MAX),
            handed_tx: AtomicU64::new(0),
        }
    }

    fn fail_next(&self) {
        self.fail.store(true, Ordering::Release);
    }

    fn fail_next_sends(&self, count: usize) {
        self.fail_send_to.store(count, Ordering::Release);
    }

    fn limit_next_batch(&self, send_count: usize) {
        self.next_batch_limit.store(send_count, Ordering::Release);
    }

    fn handed_tx(&self) -> u64 {
        self.handed_tx.load(Ordering::Acquire)
    }
}

impl TunnelTransport for FlakyTransport {
    fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr()
    }

    fn send_to(&self, dst: SocketAddr, datagram: &[u8]) -> Result<usize, TunnelError> {
        self.handed_tx.fetch_add(1, Ordering::Relaxed);
        if self
            .fail_send_to
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(TunnelError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "injected send failure",
            )));
        }
        self.inner.send_to(dst, datagram)
    }

    fn send_segments(&self, dst: SocketAddr, buf: &[u8], seg: usize) -> usize {
        let step = seg.max(1);
        let total = buf.len().div_ceil(step);
        self.handed_tx.fetch_add(total as u64, Ordering::Relaxed);
        let limit = self.next_batch_limit.swap(usize::MAX, Ordering::AcqRel);
        if limit != usize::MAX {
            return buf
                .chunks(step)
                .take(limit)
                .filter(|d| self.inner.send_to(dst, d).is_ok())
                .count();
        }
        self.inner.send_segments(dst, buf, seg)
    }

    fn try_recv_from(&self, buf: &mut [u8]) -> Result<Option<(usize, SocketAddr)>, TunnelError> {
        if self.fail.swap(false, Ordering::AcqRel) {
            return Err(TunnelError::Io(std::io::Error::other("injected")));
        }
        self.inner.try_recv_from(buf)
    }

    fn recv_fd(&self) -> Option<RawFd> {
        self.inner.recv_fd()
    }
}

#[test]
fn tunnel_recv_error_is_counted_and_does_not_stall_the_socket() {
    let c = Cluster::new();
    let sw1 = c.switch(1);
    let flaky = Arc::new(FlakyTransport::new());
    let sw2 = c.switch_on(
        SwitchConfig::new(2, 1, [0x5A; 32], [0xC3; 32]),
        Arc::clone(&flaky) as _,
    );
    let (port_a, mut a) = shm_pair();
    let (port_b, mut b) = shm_pair();
    let ip_a = c.register(&sw1, JobId::new(11, 1), port_a);
    let ip_b = c.register(&sw2, JobId::new(11, 2), port_b);
    let _r1 = Running::start(&sw1);
    let _r2 = Running::start(&sw2);
    assert!(settle(&sw1) && settle(&sw2), "loops never went idle");

    // The datagram's edge wakes switch 2, whose first receive then fails; it must retry rather
    // than wait for another datagram.
    flaky.fail_next();
    a.tx_send(&ping(ip_a, ip_b, 5)).expect("tx_send");
    assert_eq!(ping_index(&recv(&mut b)), 5);
    assert_eq!(sw2.stats().tunnel_recv_errors, 1);
}

fn poll_rx_until(sw: &Switch, want_rx: u64) {
    let deadline = Instant::now() + RECV_TIMEOUT;
    while sw.stats().tunnel_rx_datagrams < want_rx {
        sw.poll_tunnel_rx();
        if sw.stats().tunnel_rx_datagrams >= want_rx {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {want_rx} tunnel rx datagrams (got {})",
            sw.stats().tunnel_rx_datagrams
        );
        thread::yield_now();
    }
}

fn assert_tx_conservation(sw: &Switch, transport: &FlakyTransport) {
    let st = sw.stats();
    assert_eq!(
        transport.handed_tx(),
        st.tunnel_tx_datagrams + st.tunnel_tx_failed_datagrams,
        "handed != sent + failed (handed={}, sent={}, failed={})",
        transport.handed_tx(),
        st.tunnel_tx_datagrams,
        st.tunnel_tx_failed_datagrams,
    );
}

fn edge_ingress_ipv6(sw: &Switch) -> Ipv6Addr {
    let p = sw.address_config().edge_ingress_prefix;
    Ipv6Addr::from([
        p[0], p[1], p[2], p[3], p[4], p[5], 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
    ])
}

#[test]
fn tunnel_tx_failed_batched_run_counts_unsent_segments() {
    let c = Cluster::new();
    let flaky = Arc::new(FlakyTransport::new());
    let mut cfg1 = SwitchConfig::new(1, 1, [0x5A; 32], [0xC3; 32]);
    cfg1.tunnel_tx_gso = true;
    let sw1 = c.switch_on(cfg1, Arc::clone(&flaky) as _);
    let sw2 = c.switch(2);

    let mesh = MeshSet::new(&[MESH_ID_BIT | 7]).expect("mesh");
    let (id_a, id_b) = (JobId::new(12, 1), JobId::new(12, 2));
    let (port_a, a) = InMemoryNicPort::pair(64);
    let (port_b, b) = InMemoryNicPort::pair(64);
    let ip_a = sw1
        .register_sandbox(registration(id_a, Arc::new(port_a)))
        .expect("register a");
    sw1.set_mesh_memberships(id_a, 0, mesh).expect("mesh a");

    let mut reg_b = registration(id_b, Arc::new(port_b));
    reg_b.network_id = NETWORK + 1;
    let ip_b = sw2.register_sandbox(reg_b).expect("register b");
    sw2.set_mesh_memberships(id_b, 0, mesh).expect("mesh b");
    c.locations.upsert(LocationEntry {
        job_id: id_b,
        worker_id: sw2.worker_id(),
        worker_addr: sw2.local_tunnel_addr(),
        region_id: sw2.region_id(),
        epoch: PlacementEpoch(1),
        tenant_id: 1,
        environment_id: 0,
        network_id: NETWORK + 1,
        mesh_ids: mesh,
    });

    const N: u32 = 10;
    const K: usize = 3;
    for n in 0..N {
        a.tx_send(ping(ip_a, ip_b, n)).expect("tx_send");
    }
    flaky.limit_next_batch(K);
    assert_eq!(sw1.poll_sandbox_tx(), N as usize);

    let st = sw1.stats();
    assert_eq!(st.tunnel_tx_batched_sends, 1);
    assert_eq!(st.tunnel_tx_datagrams, K as u64);
    assert_eq!(st.tunnel_tx_failed_datagrams, (N as usize - K) as u64);
    // Mesh routing decision is counted before the tunnel send; subtracting failed yields sent.
    assert_eq!(st.mesh_forwarded_frames, u64::from(N));
    assert_eq!(
        st.mesh_forwarded_frames - st.tunnel_tx_failed_datagrams,
        st.tunnel_tx_datagrams
    );
    assert_tx_conservation(&sw1, &flaky);

    poll_rx_until(&sw2, K as u64);
    let mut got = Vec::new();
    b.rx_recv_batch(&mut got, N as usize);
    assert_eq!(got.len(), K);
    assert_eq!(
        got.iter().map(ping_index).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );

    // Single-datagram run inside `send_run` (`tunnel_tx_gso = true`, `count == 1`) also counts.
    flaky.fail_next_sends(1);
    a.tx_send(ping(ip_a, ip_b, 99)).expect("tx_send");
    assert_eq!(sw1.poll_sandbox_tx(), 1);
    let st = sw1.stats();
    assert_eq!(st.tunnel_tx_batched_sends, 1);
    assert_eq!(st.tunnel_tx_datagrams, K as u64);
    assert_eq!(st.tunnel_tx_failed_datagrams, (N as usize - K + 1) as u64);
    assert_eq!(st.mesh_forwarded_frames, u64::from(N) + 1);
    assert_tx_conservation(&sw1, &flaky);
}

#[test]
fn tunnel_tx_failed_unbatched_data_frame_is_counted() {
    let c = Cluster::new();
    let flaky = Arc::new(FlakyTransport::new());
    let mut cfg1 = SwitchConfig::new(1, 1, [0x5A; 32], [0xC3; 32]);
    cfg1.tunnel_tx_gso = false;
    let sw1 = c.switch_on(cfg1, Arc::clone(&flaky) as _);
    let sw2 = c.switch(2);

    let (port_a, a) = InMemoryNicPort::pair(16);
    let (port_b, b) = InMemoryNicPort::pair(16);
    let ip_a = c.register(&sw1, JobId::new(13, 1), Arc::new(port_a));
    let ip_b = c.register(&sw2, JobId::new(13, 2), Arc::new(port_b));

    flaky.fail_next_sends(1);
    a.tx_send(ping(ip_a, ip_b, 1)).expect("tx_send");
    assert_eq!(sw1.poll_sandbox_tx(), 1);

    let st = sw1.stats();
    assert_eq!(st.tunnel_tx_datagrams, 0);
    assert_eq!(st.tunnel_tx_failed_datagrams, 1);
    assert_eq!(st.tunnel_tx_batched_sends, 0);
    assert_tx_conservation(&sw1, &flaky);
    assert_eq!(sw2.poll_tunnel_rx(), 0);

    // Next frame succeeds; counters reflect 1 sent + 1 failed = 2 handed.
    a.tx_send(ping(ip_a, ip_b, 2)).expect("tx_send");
    assert_eq!(sw1.poll_sandbox_tx(), 1);
    let st = sw1.stats();
    assert_eq!(st.tunnel_tx_datagrams, 1);
    assert_eq!(st.tunnel_tx_failed_datagrams, 1);
    assert_tx_conservation(&sw1, &flaky);

    poll_rx_until(&sw2, 1);
    let mut got = Vec::new();
    b.rx_recv_batch(&mut got, 4);
    assert_eq!(got.len(), 1);
    assert_eq!(ping_index(&got[0]), 2);
}

#[test]
fn tunnel_tx_failed_moved_control_frame_is_counted() {
    let c = Cluster::new();
    let edge_sock = UdpSocket::bind("127.0.0.1:0").expect("bind edge");
    edge_sock
        .set_read_timeout(Some(RECV_TIMEOUT))
        .expect("set_read_timeout");
    let edge_addr = edge_sock.local_addr().expect("edge local_addr");

    let flaky = Arc::new(FlakyTransport::new());
    let mut cfg1 = SwitchConfig::new(1, 1, [0x5A; 32], [0xC3; 32]);
    cfg1.authenticated_edges.insert(edge_addr);
    let crypto = cfg1.tunnel_crypto.clone();
    let sw1 = c.switch_on(cfg1, Arc::clone(&flaky) as _);
    let sw2 = c.switch(2);

    let id_b = JobId::new(14, 1);
    let (port_b, _b) = InMemoryNicPort::pair(16);
    let ip_b = c.register(&sw1, id_b, Arc::new(port_b));

    sw1.begin_move_out(
        id_b,
        0,
        sw2.worker_id(),
        sw2.local_tunnel_addr(),
        sw2.region_id(),
        PlacementEpoch(2),
    )
    .expect("begin_move_out");

    // An authenticated edge-ingress packet for a moving-out sandbox triggers NotifyMovedOnly,
    // which sends only a `Moved` control frame back to the edge.
    let inner = build_ipv6_udp_packet(edge_ingress_ipv6(&sw1), ip_b, 443, 8080, b"hi");
    let hdr = TunnelHeader::data(
        id_b,
        NETWORK,
        PlacementEpoch(1),
        1,
        1,
        TunnelFlags::EDGE_INGRESS,
        inner.len() as u32,
    );
    let wire =
        encode_tunnel_datagram(hdr, &inner, &crypto, &NonceGenerator::new()).expect("encode");

    flaky.fail_next_sends(1);
    edge_sock
        .send_to(&wire, sw1.local_tunnel_addr())
        .expect("send edge ingress");
    poll_rx_until(&sw1, 1);

    let st = sw1.stats();
    assert_eq!(st.edge_ingress_moved_notified, 1);
    assert_eq!(st.moved_control_sent, 0);
    assert_eq!(st.tunnel_tx_datagrams, 0);
    assert_eq!(st.tunnel_tx_failed_datagrams, 1);
    assert_tx_conservation(&sw1, &flaky);

    // Repeat without failure: `Moved` succeeds and is received by the edge.
    edge_sock
        .send_to(&wire, sw1.local_tunnel_addr())
        .expect("send edge ingress 2");
    poll_rx_until(&sw1, 2);

    let st = sw1.stats();
    assert_eq!(st.edge_ingress_moved_notified, 2);
    assert_eq!(st.moved_control_sent, 1);
    assert_eq!(st.tunnel_tx_datagrams, 1);
    assert_eq!(st.tunnel_tx_failed_datagrams, 1);
    assert_tx_conservation(&sw1, &flaky);

    let mut rx_buf = [0u8; 2048];
    let (n, _) = edge_sock.recv_from(&mut rx_buf).expect("recv Moved");
    let (dec_hdr, _) = decode_tunnel_datagram(&rx_buf[..n], 1, &crypto).expect("decode Moved");
    assert_eq!(dec_hdr.msg_type, TunnelMessageType::Moved);

    // A peer-switch straggler triggers ForwardStraggler (1 Data forward + 1 Moved control):
    // failing both sends counts 2 failed datagrams while move_out_stragglers_forwarded still
    // records the routing decision.
    let straggler_hdr = TunnelHeader::data(
        id_b,
        NETWORK,
        PlacementEpoch(1),
        1,
        1,
        TunnelFlags::NONE,
        inner.len() as u32,
    );
    let straggler_wire =
        encode_tunnel_datagram(straggler_hdr, &inner, &crypto, &NonceGenerator::new())
            .expect("encode straggler");
    flaky.fail_next_sends(2);
    edge_sock
        .send_to(&straggler_wire, sw1.local_tunnel_addr())
        .expect("send straggler");
    poll_rx_until(&sw1, 3);

    let st = sw1.stats();
    assert_eq!(st.move_out_stragglers_forwarded, 1);
    assert_eq!(st.moved_control_sent, 1);
    assert_eq!(st.tunnel_tx_datagrams, 1);
    assert_eq!(st.tunnel_tx_failed_datagrams, 3);
    assert_tx_conservation(&sw1, &flaky);
}

#[test]
fn tunnel_tx_all_succeed_keeps_failed_counter_zero() {
    let c = Cluster::new();
    let edge_sock = UdpSocket::bind("127.0.0.1:0").expect("bind edge");
    edge_sock
        .set_read_timeout(Some(RECV_TIMEOUT))
        .expect("set_read_timeout");
    let edge_addr = edge_sock.local_addr().expect("edge local_addr");

    let flaky_gso = Arc::new(FlakyTransport::new());
    let mut cfg1 = SwitchConfig::new(1, 1, [0x5A; 32], [0xC3; 32]);
    cfg1.tunnel_tx_gso = true;
    cfg1.authenticated_edges.insert(edge_addr);
    let crypto = cfg1.tunnel_crypto.clone();
    let sw1 = c.switch_on(cfg1, Arc::clone(&flaky_gso) as _);

    let flaky_plain = Arc::new(FlakyTransport::new());
    let mut cfg2 = SwitchConfig::new(2, 1, [0x5A; 32], [0xC3; 32]);
    cfg2.tunnel_tx_gso = false;
    let sw2 = c.switch_on(cfg2, Arc::clone(&flaky_plain) as _);

    let (id_a, id_b, id_m) = (JobId::new(15, 1), JobId::new(15, 2), JobId::new(15, 3));
    let (port_a, a) = InMemoryNicPort::pair(32);
    let (port_b, b) = InMemoryNicPort::pair(32);
    let (port_m, _m) = InMemoryNicPort::pair(16);
    let ip_a = c.register(&sw1, id_a, Arc::new(port_a));
    let ip_b = c.register(&sw2, id_b, Arc::new(port_b));
    let ip_m = c.register(&sw1, id_m, Arc::new(port_m));

    // Batched run on sw1 (8 frames).
    for n in 0..8u32 {
        a.tx_send(ping(ip_a, ip_b, n)).expect("tx_send a");
    }
    assert_eq!(sw1.poll_sandbox_tx(), 8);
    poll_rx_until(&sw2, 8);
    let mut got_b = Vec::new();
    b.rx_recv_batch(&mut got_b, 16);
    assert_eq!(got_b.len(), 8);

    // Unbatched sends on sw2 (3 frames).
    for n in 0..3u32 {
        b.tx_send(ping(ip_b, ip_a, n)).expect("tx_send b");
    }
    assert_eq!(sw2.poll_sandbox_tx(), 3);
    poll_rx_until(&sw1, 3);
    let mut got_a = Vec::new();
    a.rx_recv_batch(&mut got_a, 16);
    assert_eq!(got_a.len(), 3);

    // Control frame (`Moved`) on sw1.
    sw1.begin_move_out(
        id_m,
        0,
        sw2.worker_id(),
        sw2.local_tunnel_addr(),
        sw2.region_id(),
        PlacementEpoch(2),
    )
    .expect("begin_move_out");
    let inner = build_ipv6_udp_packet(edge_ingress_ipv6(&sw1), ip_m, 443, 8080, b"ok");
    let hdr = TunnelHeader::data(
        id_m,
        NETWORK,
        PlacementEpoch(1),
        1,
        1,
        TunnelFlags::EDGE_INGRESS,
        inner.len() as u32,
    );
    let wire =
        encode_tunnel_datagram(hdr, &inner, &crypto, &NonceGenerator::new()).expect("encode");
    edge_sock
        .send_to(&wire, sw1.local_tunnel_addr())
        .expect("send edge ingress");
    poll_rx_until(&sw1, 4);

    let st1 = sw1.stats();
    assert_eq!(st1.tunnel_tx_batched_sends, 1);
    assert_eq!(st1.tunnel_tx_datagrams, 9);
    assert_eq!(st1.tunnel_tx_failed_datagrams, 0);
    assert_eq!(st1.moved_control_sent, 1);
    assert_tx_conservation(&sw1, &flaky_gso);

    let st2 = sw2.stats();
    assert_eq!(st2.tunnel_tx_batched_sends, 0);
    assert_eq!(st2.tunnel_tx_datagrams, 3);
    assert_eq!(st2.tunnel_tx_failed_datagrams, 0);
    assert_tx_conservation(&sw2, &flaky_plain);
}

/// The real UDP transport: an IPv4 socket refuses an IPv6 destination at once.
#[test]
fn tunnel_tx_failed_on_udp_transport_is_counted() {
    let c = Cluster::new();
    let sw1 = c.switch(1);
    let sw2 = c.switch(2);

    let (id_a, id_b) = (JobId::new(16, 1), JobId::new(16, 2));
    let (port_a, a) = InMemoryNicPort::pair(32);
    let (port_b, _b) = InMemoryNicPort::pair(32);
    let ip_a = c.register(&sw1, id_a, Arc::new(port_a));
    let ip_b = sw2
        .register_sandbox(registration(id_b, Arc::new(port_b)))
        .expect("register b");
    c.locations.upsert(LocationEntry {
        job_id: id_b,
        worker_id: sw2.worker_id(),
        worker_addr: "[::1]:1".parse().unwrap(),
        region_id: sw2.region_id(),
        epoch: PlacementEpoch(1),
        tenant_id: 1,
        environment_id: 0,
        network_id: NETWORK,
        mesh_ids: MeshSet::EMPTY,
    });

    const N: u32 = 10;
    for n in 0..N {
        a.tx_send(ping(ip_a, ip_b, n)).expect("tx_send");
    }
    assert_eq!(sw1.poll_sandbox_tx(), N as usize);
    let st = sw1.stats();
    assert_eq!(st.tunnel_tx_batched_sends, 1);
    assert_eq!(st.tunnel_tx_datagrams, 0);
    assert_eq!(st.tunnel_tx_failed_datagrams, u64::from(N));

    a.tx_send(ping(ip_a, ip_b, N)).expect("tx_send");
    assert_eq!(sw1.poll_sandbox_tx(), 1);
    let st = sw1.stats();
    assert_eq!(st.tunnel_tx_datagrams, 0);
    assert_eq!(st.tunnel_tx_failed_datagrams, u64::from(N) + 1);
    assert_eq!(sw2.poll_tunnel_rx(), 0);
}
