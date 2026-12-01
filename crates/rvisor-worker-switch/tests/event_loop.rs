#![forbid(unsafe_code)]

//! Wake sources of the event-driven [`Switch::run`] loop. Each test idles the loop first, so it
//! fails if the wake source it exercises is not in the epoll set (the loop has no fallback timer
//! while every port and the tunnel have a wake fd).

use std::net::{Ipv6Addr, SocketAddr};
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory, InMemoryNicPort,
    LocationEntry, ManualClock, MeshSet, MockUpstreamResolver, NicFrame, NicPort, RateLimits,
    SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig, TunnelError, TunnelTransport,
    UdpTunnelTransport, WardenShmNicHandle, build_ipv6_udp_packet,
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

/// UDP transport whose next receive fails once after [`FlakyTransport::fail_next`].
struct FlakyTransport {
    inner: UdpTunnelTransport,
    fail: AtomicBool,
}

impl FlakyTransport {
    fn fail_next(&self) {
        self.fail.store(true, Ordering::Release);
    }
}

impl TunnelTransport for FlakyTransport {
    fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr()
    }

    fn send_to(&self, dst: SocketAddr, datagram: &[u8]) -> Result<usize, TunnelError> {
        self.inner.send_to(dst, datagram)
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
    let flaky = Arc::new(FlakyTransport {
        inner: UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind"),
        fail: AtomicBool::new(false),
    });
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
