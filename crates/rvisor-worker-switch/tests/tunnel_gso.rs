#![forbid(unsafe_code)]

//! [`SwitchConfig::tunnel_tx_gso`]: tunnel datagrams queued within one batch and handed to the
//! transport together (`UDP_SEGMENT` on [`UdpTunnelTransport`]), against peers on either path.

use std::net::{Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory, LocationEntry, ManualClock,
    MeshSet, MockUpstreamResolver, NicFrame, NicPort, RateLimits, SandboxRegistration,
    SharedMemNicPort, Switch, SwitchConfig, TunnelTransport, UdpTunnelTransport,
    WardenShmNicHandle, build_ipv6_udp_packet,
};

const NETWORK: u64 = 42;
const KEY: [u8; 32] = [0x11; 32];

struct Cluster {
    locations: Arc<InMemoryLocationDirectory>,
}

impl Cluster {
    fn new() -> Self {
        Self {
            locations: Arc::new(InMemoryLocationDirectory::new()),
        }
    }

    fn switch(&self, worker_id: u64, gso: bool) -> Arc<Switch> {
        let mut cfg = SwitchConfig::new(worker_id, 1, [0x5A; 32], [0xC3; 32]);
        cfg.tunnel_crypto.intra_region_key = Some(KEY);
        cfg.tunnel_tx_gso = gso;
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        Arc::new(
            Switch::new(
                cfg,
                Arc::new(UdpTunnelTransport::bind(addr).expect("bind")),
                Arc::clone(&self.locations) as _,
                Arc::new(InMemoryAliasDirectory::new()),
                Arc::new(MockUpstreamResolver::new()),
                Arc::new(ManualClock::new(10_000)),
                None,
            )
            .expect("Switch::new"),
        )
    }

    fn register(&self, sw: &Switch, job_id: JobId) -> (Ipv6Addr, WardenShmNicHandle) {
        let (port, warden) = SharedMemNicPort::pair().expect("shm pair");
        let ip = sw
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: 1,
                network_id: NETWORK,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![],
                dedicated_ingress_ips: vec![],
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port) as Arc<dyn NicPort>,
                imported_state: None,
            })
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
        (ip, warden)
    }
}

/// Runs [`Switch::run`] on its own thread; stops and joins on drop.
struct Running(Arc<Switch>, Option<JoinHandle<()>>);

impl Running {
    fn start(sw: &Arc<Switch>) -> Self {
        let bg = Arc::clone(sw);
        Self(Arc::clone(sw), Some(thread::spawn(move || bg.run())))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.stop();
        if let Some(h) = self.1.take() {
            let _ = h.join();
        }
    }
}

// A UDP datagram whose payload is `pad` bytes followed by `n`.
fn ping(src: Ipv6Addr, dst: Ipv6Addr, n: u32, pad: usize) -> NicFrame {
    let mut body = vec![0xA5; pad];
    body.extend_from_slice(&n.to_le_bytes());
    NicFrame::new_ip(build_ipv6_udp_packet(src, dst, 40_000, 50_000, &body))
}

fn ping_index(frame: &NicFrame) -> u32 {
    let p = &frame.payload;
    u32::from_le_bytes(p[p.len() - 4..].try_into().unwrap())
}

// Runs of equal sizes with size changes, a short frame closing a run, and lone small frames.
fn pad_for(n: u32) -> usize {
    match n % 50 {
        0..=19 => 1200,
        20 => 30,
        21..=39 => 800,
        40 => 1200,
        _ => (n as usize * 37) % 1300,
    }
}

fn send_and_check(
    from: &mut WardenShmNicHandle,
    to: &mut WardenShmNicHandle,
    src: Ipv6Addr,
    dst: Ipv6Addr,
    count: u32,
) {
    for n in 0..count {
        while from.tx_send(&ping(src, dst, n, pad_for(n))).is_err() {
            thread::yield_now();
        }
    }
    for n in 0..count {
        let f = to
            .recv_blocking(Some(Duration::from_secs(2)))
            .expect("frame across the tunnel");
        assert_eq!(ping_index(&f), n, "order across the tunnel");
        assert_eq!(f.payload.len(), 48 + 4 + pad_for(n), "frame {n} size");
    }
}

#[test]
fn gso_switch_and_plain_switch_interoperate_in_order_with_mixed_sizes() {
    let c = Cluster::new();
    let gso = c.switch(1, true);
    let plain = c.switch(2, false);
    let (ip_a, mut a) = c.register(&gso, JobId::new(1, 1));
    let (ip_b, mut b) = c.register(&plain, JobId::new(1, 2));
    let _r1 = Running::start(&gso);
    let _r2 = Running::start(&plain);

    send_and_check(&mut a, &mut b, ip_a, ip_b, 400);
    send_and_check(&mut b, &mut a, ip_b, ip_a, 400);
    assert_eq!(gso.stats().tunnel_tx_datagrams, 400);
    assert_eq!(plain.stats().tunnel_tx_datagrams, 400);
    assert!(
        gso.stats().tunnel_tx_batched_sends > 0,
        "no datagrams were batched"
    );
    assert_eq!(plain.stats().tunnel_tx_batched_sends, 0);
}

#[test]
fn lone_datagram_is_sent_at_the_end_of_its_batch() {
    let c = Cluster::new();
    let gso = c.switch(1, true);
    let plain = c.switch(2, false);
    let (ip_a, mut a) = c.register(&gso, JobId::new(2, 1));
    let (ip_b, mut b) = c.register(&plain, JobId::new(2, 2));
    let _r1 = Running::start(&gso);
    let _r2 = Running::start(&plain);
    for n in 0..20 {
        let t0 = Instant::now();
        a.tx_send(&ping(ip_a, ip_b, n, 0)).expect("tx_send");
        let f = b
            .recv_blocking(Some(Duration::from_secs(2)))
            .expect("lone frame delivered");
        assert_eq!(ping_index(&f), n);
        // Nothing else is sent, so a held datagram would never arrive.
        assert!(t0.elapsed() < Duration::from_secs(1));
    }
}

fn receiver() -> UdpSocket {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rvisor_worker_switch::configure_udp_socket_buffers(&rx, 4 << 20, 0);
    rx.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    rx
}

fn segments(count: usize, seg: usize, last: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    for i in 0..count {
        let len = if i + 1 == count { last } else { seg };
        let mut d = vec![0u8; len];
        d[..4].copy_from_slice(&(i as u32).to_le_bytes());
        buf.extend_from_slice(&d);
    }
    buf
}

fn received(rx: &UdpSocket, count: usize) -> Vec<(u32, usize)> {
    let mut buf = [0u8; 65_536];
    let mut got = Vec::new();
    while got.len() < count {
        let Ok(n) = rx.recv(&mut buf) else { break };
        got.push((u32::from_le_bytes(buf[..4].try_into().unwrap()), n));
    }
    got
}

#[test]
fn send_segments_puts_each_datagram_on_the_wire_with_a_short_last_one() {
    let tx = UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let rx = receiver();
    let dst = rx.local_addr().unwrap();
    let buf = segments(40, 1372, 500);
    assert_eq!(tx.send_segments(dst, &buf, 1372), 40);
    let want: Vec<(u32, usize)> = (0..40)
        .map(|i| (i, if i == 39 { 500 } else { 1372 }))
        .collect();
    assert_eq!(received(&rx, 40), want);
}

#[test]
fn send_segments_falls_back_to_one_send_each_when_the_kernel_refuses() {
    let tx = UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let rx = receiver();
    let dst = rx.local_addr().unwrap();
    // More segments than any kernel's UDP_MAX_SEGMENTS: the UDP_SEGMENT send is refused.
    let buf = segments(300, 16, 16);
    assert_eq!(tx.send_segments(dst, &buf, 16), 300);
    let got = received(&rx, 300);
    assert_eq!(got.len(), 300);
    assert!(
        got.iter()
            .enumerate()
            .all(|(i, &(n, len))| n == i as u32 && len == 16)
    );
    let gso_after_refusal = tx.gso_enabled();

    tx.disable_gso();
    assert!(!tx.gso_enabled());
    let buf = segments(10, 1000, 10);
    assert_eq!(tx.send_segments(dst, &buf, 1000), 10);
    assert_eq!(received(&rx, 10).len(), 10);
    // EINVAL for one send leaves UDP_SEGMENT on for the next.
    assert_eq!(
        gso_after_refusal,
        cfg!(target_os = "linux")
            && UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap())
                .unwrap()
                .gso_enabled()
    );
}
