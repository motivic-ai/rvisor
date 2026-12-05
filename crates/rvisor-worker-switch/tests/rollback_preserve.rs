#![forbid(unsafe_code)]

//! End-to-end integration tests for Wave 4 PR 2 (#3163): zero-teardown switch
//! preservation across in-place `sb.rollback(snap)`.
//!
//! Exercises real `Switch` (`Switch::run` event loop) + `HostSocketUplink` + real
//! loopback TCP listener + two sandboxes (`NetStack` + `SharedMemNicPort` +
//! `WardenShmNicPump`) sharing a private mesh with mesh DNS alias resolution.

mod support;

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_net::abi::{AF_INET, AF_INET6, MsgFlags};
use rvisor_kernel_net::addr::{JobId as NetJobId, SandboxNetworkIdentity};
use rvisor_kernel_net::nat::EgressPortBlock;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr, TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::udp::UdpSocketId;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{CapturedFrame, NicFrameMeta, VecTxSink};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    DNS_TYPE_AAAA, DnsMessage, EgressBlock, EgressPolicy, HostSocketUplink, HostUplinkConfig,
    InMemoryAliasDirectory, InMemoryLocationDirectory, IpCidr, MESH_ID_BIT, MeshMemberships,
    MeshSet, MockUpstreamResolver, NicPort, RateLimits, SandboxRegistration,
    SandboxRollbackOptions, SharedMemNicPort, ShmNicError, Switch, SwitchConfig,
    SystemMonotonicClock, UdpTunnelTransport, WardenNicDriver, WardenShmNicHandle,
    WardenShmNicPump, build_dns_query,
};
use support::{DNS_PROXY, EAGAIN, PUBLIC_IP, REGION, WAIT, parse_single_aaaa_answer, wait_until};

const DIALLED: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 10);
const TENANT_ID: u64 = 7;
const ENV_ID: u32 = 1;
const MESH_ID: u64 = MESH_ID_BIT | 42;

fn dialled(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddrBytes::from_v4(DIALLED), port)
}

fn allow_dialled() -> EgressPolicy {
    EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(198, 51, 100, 0), 24)])
}

fn host_listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn accept_conn(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let mut conn = None;
    wait_until("host listener accept", || {
        conn = listener.accept().ok();
        conn.is_some()
    });
    let (conn, peer) = conn.unwrap();
    assert!(peer.ip().is_loopback());
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(WAIT)).unwrap();
    conn.set_write_timeout(Some(WAIT)).unwrap();
    conn
}

struct GuestDriver {
    stack: Arc<NetStack>,
    epoch: Instant,
    pending_tx: Mutex<VecDeque<CapturedFrame>>,
    tx_waker: OnceLock<Arc<dyn Fn() + Send + Sync>>,
    rx_frames: AtomicU64,
    tx_frames: AtomicU64,
}

impl GuestDriver {
    fn now_us(&self) -> u64 {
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

impl WardenNicDriver for GuestDriver {
    fn process_rx_batch(&self, frames: &[(NicFrameMeta, &[u8])]) {
        let _ = self.stack.process_rx_batch(frames, self.now_us());
        self.rx_frames
            .fetch_add(frames.len() as u64, Ordering::Relaxed);
        self.wake_tx_if_pending();
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut sink, self.now_us());
        self.tx_frames
            .fetch_add(sink.frames.len() as u64, Ordering::Relaxed);
        let mut pending = self.pending_tx.lock().unwrap();
        pending.extend(sink.frames);
        let mut emitted = 0;
        while let Some(frame) = pending.pop_front() {
            if emit(frame.meta, &frame.bytes).is_err() {
                pending.push_front(frame);
                break;
            }
            emitted += 1;
        }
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

struct GuestSandbox {
    stack: Arc<NetStack>,
    driver: Arc<GuestDriver>,
    pump: WardenShmNicPump,
}

impl GuestSandbox {
    fn now_us(&self) -> u64 {
        self.driver.now_us()
    }

    fn connect(&self, remote: SocketAddr) -> TcpSocketId {
        let sock = self.stack.tcp_socket(AF_INET).unwrap();
        let _ = self.stack.tcp_connect(sock, remote, self.now_us());
        self.pump.wake_tx();
        wait_until("guest tcp connect", || {
            self.stack.tcp_state(sock) == Some(TcpState::Established)
        });
        sock
    }

    fn send_all(&self, sock: TcpSocketId, data: &[u8]) {
        let mut sent = 0;
        wait_until("guest tcp send", || {
            match self.stack.tcp_send(sock, &data[sent..], self.now_us()) {
                Ok((n, _)) => {
                    sent += n;
                    if n > 0 {
                        self.pump.wake_tx();
                    }
                }
                Err(e) if e.0 == EAGAIN => {}
                Err(e) => panic!("guest tcp_send error: {}", e.0),
            }
            sent == data.len()
        });
    }

    fn recv_exact(&self, sock: TcpSocketId, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut got = 0;
        wait_until("guest tcp recv", || {
            match self
                .stack
                .tcp_recv(sock, &mut out[got..], false, self.now_us())
            {
                Ok((0, _)) => panic!("unexpected EOF after {got} of {len} bytes"),
                Ok((n, _)) => {
                    got += n;
                    self.pump.wake_tx();
                }
                Err(e) if e.0 == EAGAIN => {}
                Err(e) => panic!("guest tcp_recv error: {}", e.0),
            }
            got == len
        });
        out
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
        let mut buf = vec![0u8; 4096];
        let mut got = None;
        wait_until("guest udp recv", || {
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
}

struct RollbackWorld {
    switch: Arc<Switch>,
    uplink: Arc<HostSocketUplink>,
    aliases: Arc<InMemoryAliasDirectory>,
    switch_loop: Option<JoinHandle<()>>,
}

impl RollbackWorld {
    fn new() -> Self {
        let mut cfg = SwitchConfig::new(1, REGION, [0x5a; 32], [0xc3; 32]);
        cfg.tunnel_crypto.intra_region_key = Some([0x22; 32]);
        let transport = Arc::new(UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap());
        let aliases = Arc::new(InMemoryAliasDirectory::new());
        let switch = Arc::new(
            Switch::new(
                cfg,
                transport,
                Arc::new(InMemoryLocationDirectory::new()),
                aliases.clone(),
                Arc::new(MockUpstreamResolver::new()),
                Arc::new(SystemMonotonicClock::new()),
                None,
            )
            .expect("Switch::new"),
        );
        let uplink_cfg = HostUplinkConfig {
            redirects: vec![(IpAddr::V4(DIALLED), IpAddr::V4(Ipv4Addr::LOCALHOST))],
            ..HostUplinkConfig::default()
        };
        let uplink = HostSocketUplink::attach(&switch, uplink_cfg).expect("attach uplink");
        let sw_bg = Arc::clone(&switch);
        let switch_loop = thread::Builder::new()
            .name("rollback-switch-loop".to_owned())
            .spawn(move || sw_bg.run())
            .expect("spawn switch loop");
        Self {
            switch,
            uplink,
            aliases,
            switch_loop: Some(switch_loop),
        }
    }

    fn spawn_sandbox(
        &self,
        job_id: JobId,
        network_id: u64,
        port_base: u16,
        port_len: u16,
    ) -> (GuestSandbox, Ipv6Addr, EgressBlock) {
        let (port, warden_nic) = SharedMemNicPort::pair().expect("shm nic pair");
        let block = EgressBlock {
            region_id: REGION,
            public_ipv4: PUBLIC_IP,
            port_base,
            port_len,
        };
        let ipv6 = self
            .switch
            .register_sandbox(SandboxRegistration {
                job_id,
                tenant_id: TENANT_ID,
                network_id,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: vec![block],
                dedicated_ingress_ips: vec![],
                egress_policy: allow_dialled(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port) as Arc<dyn NicPort>,
                imported_state: None,
            })
            .expect("register_sandbox");

        let sb = build_guest_sandbox(job_id, warden_nic, port_base, port_len);
        (sb, ipv6, block)
    }
}

impl Drop for RollbackWorld {
    fn drop(&mut self) {
        self.switch.stop();
        if let Some(h) = self.switch_loop.take() {
            let _ = h.join();
        }
    }
}

fn build_guest_sandbox(
    job_id: JobId,
    warden_nic: WardenShmNicHandle,
    port_base: u16,
    port_len: u16,
) -> GuestSandbox {
    let identity =
        SandboxNetworkIdentity::new_default(NetJobId::new(job_id.shard, job_id.sequence));
    let stack = Arc::new(NetStack::new(identity, 4, TcpConfig::default()));
    stack.add_egress_block(EgressPortBlock::new(REGION, PUBLIC_IP, port_base, port_len));
    let driver = Arc::new(GuestDriver {
        stack: Arc::clone(&stack),
        epoch: Instant::now(),
        pending_tx: Mutex::new(VecDeque::new()),
        tx_waker: OnceLock::new(),
        rx_frames: AtomicU64::new(0),
        tx_frames: AtomicU64::new(0),
    });
    let pump = WardenShmNicPump::spawn_default(
        warden_nic,
        Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
    )
    .expect("spawn shm pump");
    let _ = driver.tx_waker.set(pump.tx_waker());
    GuestSandbox {
        stack,
        driver,
        pump,
    }
}

fn resolve_aaaa(sb: &GuestSandbox, name: &str) -> Ipv6Addr {
    let sock = sb.udp_socket();
    let proxy = SocketAddr::new(IpAddrBytes::from_v4(DNS_PROXY), 53);
    sb.udp_send(sock, &build_dns_query(0x4242, name, DNS_TYPE_AAAA), proxy);
    let (reply, from) = sb.udp_recv(sock);
    assert_eq!(from, proxy);
    let _ = sb.stack.udp_close(sock);
    let msg = DnsMessage::parse(&reply).expect("parse DNS reply");
    parse_single_aaaa_answer(&msg)
}

fn exchange_mesh_udp(
    sender: &GuestSandbox,
    sender_ip: Ipv6Addr,
    receiver: &GuestSandbox,
    receiver_ip: Ipv6Addr,
    port: u16,
    payload: &[u8],
) {
    let rx_sock = receiver.stack.udp_socket(AF_INET6).expect("rx udp6");
    receiver
        .stack
        .udp_bind(
            rx_sock,
            SocketAddr::new(IpAddrBytes::from_v6(receiver_ip), port),
        )
        .expect("bind rx udp6");

    let tx_sock = sender.stack.udp_socket(AF_INET6).expect("tx udp6");
    sender
        .stack
        .udp_bind(tx_sock, SocketAddr::new(IpAddrBytes::from_v6(sender_ip), 0))
        .expect("bind tx udp6");

    let dst = SocketAddr::new(IpAddrBytes::from_v6(receiver_ip), port);
    sender
        .stack
        .udp_sendto(tx_sock, payload, Some(dst), sender.now_us())
        .expect("udp_sendto mesh");
    sender.pump.wake_tx();

    let mut buf = vec![0u8; 1024];
    let mut got = None;
    wait_until("mesh IPv6 UDP datagram delivery", || {
        got = receiver
            .stack
            .udp_recvfrom(rx_sock, &mut buf, MsgFlags::EMPTY)
            .ok();
        got.is_some()
    });
    let (n, from, _) = got.unwrap();
    assert_eq!(&buf[..n], payload);
    assert_eq!(from.ip, IpAddrBytes::from_v6(sender_ip));

    let _ = sender.stack.udp_close(tx_sock);
    let _ = receiver.stack.udp_close(rx_sock);
}

#[test]
fn in_place_rollback_preserves_mesh_dns_egress_and_resets_host_tcp_flows() {
    let world = RollbackWorld::new();
    let job_a = JobId::new(1, 101);
    let job_b = JobId::new(1, 102);

    // Distinct home networks (100 vs 200) so A <-> B communication relies strictly on the mesh.
    let (sb_a, ipv6_a, block_a) = world.spawn_sandbox(job_a, 100, 1024, 64);
    let (sb_b, ipv6_b, _block_b) = world.spawn_sandbox(job_b, 200, 2048, 64);

    let mesh_membership = MeshMemberships::named(&[(MESH_ID, "appmesh")]).unwrap();
    world
        .switch
        .set_mesh_memberships(job_a, ENV_ID, mesh_membership.clone())
        .expect("set mesh A");
    world
        .switch
        .set_mesh_memberships(job_b, ENV_ID, mesh_membership)
        .expect("set mesh B");
    world
        .aliases
        .set_alias(TENANT_ID, ENV_ID, MESH_ID, "web", job_a);

    let activity_a = world
        .switch
        .sandbox_activity_handle(job_a)
        .expect("activity handle A");
    assert!(activity_a.is_registered());

    // 1. Pre-rollback: mesh DNS alias resolves to ipv6_a and mesh UDP A <-> B works.
    assert_eq!(
        resolve_aaaa(&sb_b, "web.appmesh.mesh.rvisor.internal"),
        ipv6_a
    );
    exchange_mesh_udp(&sb_a, ipv6_a, &sb_b, ipv6_b, 7001, b"mesh-before-a-to-b");
    exchange_mesh_udp(&sb_b, ipv6_b, &sb_a, ipv6_a, 7002, b"mesh-before-b-to-a");

    // 2. Pre-rollback: open a real host TCP connection from sandbox A through HostSocketUplink.
    let (listener, port) = host_listener();
    let pre_sock = sb_a.connect(dialled(port));
    let mut pre_host_conn = accept_conn(&listener);
    sb_a.send_all(pre_sock, b"hello-before");
    let mut buf = [0u8; 12];
    pre_host_conn.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hello-before");
    pre_host_conn.write_all(b"reply-before").unwrap();
    assert_eq!(sb_a.recv_exact(pre_sock, 12), b"reply-before");
    assert_eq!(world.uplink.stats().tcp_open, 1);

    // 3. Trigger in-place rollback for job_a.
    let report = world
        .switch
        .rollback_sandbox_in_place(job_a, SandboxRollbackOptions::default())
        .expect("rollback_sandbox_in_place");

    assert_eq!(report.job_id, job_a);
    assert_eq!(report.ipv6, ipv6_a);
    assert_eq!(report.egress_blocks_preserved, 1);
    assert_eq!(report.mesh_count_preserved, 1);
    assert!(report.uplink_flows_reset);
    assert!(!report.nic_swapped);

    // 4. Verify zero-teardown identity preservation.
    assert!(activity_a.is_registered());
    assert_eq!(
        world.switch.mesh_memberships(job_a),
        Some(MeshSet::new(&[MESH_ID]).unwrap())
    );
    assert_eq!(
        world.switch.mesh_membership_names(job_a),
        Some(vec![Some("appmesh".to_owned())])
    );
    let attached = world.switch.attached_sandbox_metadata();
    assert!(
        attached.contains(&(job_a, vec![block_a])),
        "attached metadata missing preserved job_a: {attached:?}"
    );
    assert_eq!(world.switch.stats().sandbox_rollbacks_in_place, 1);

    // 5. Verify pre-rollback host TCP socket receives clean RST / EOF and uplink drops flow count to 0.
    let mut probe = [0u8; 16];
    let read_res = pre_host_conn.read(&mut probe);
    match read_res {
        Ok(0) => {}
        Err(ref e)
            if matches!(
                e.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe
            ) => {}
        other => panic!("expected EOF or RST on pre-rollback host socket, got {other:?}"),
    }
    drop(pre_host_conn);
    wait_until("uplink to reset pre-rollback TCP flow", || {
        let st = world.uplink.stats();
        st.tcp_open == 0 && st.sandbox_flow_resets >= 1
    });

    // 6. Post-rollback: mesh DNS alias still resolves to ipv6_a and mesh traffic A <-> B works.
    assert_eq!(
        resolve_aaaa(&sb_b, "web.appmesh.mesh.rvisor.internal"),
        ipv6_a
    );
    exchange_mesh_udp(&sb_a, ipv6_a, &sb_b, ipv6_b, 7003, b"mesh-after-a-to-b");
    exchange_mesh_udp(&sb_b, ipv6_b, &sb_a, ipv6_a, 7004, b"mesh-after-b-to-a");

    // 7. Post-rollback: brand-new TCP connection from sandbox A through HostSocketUplink succeeds.
    let post_sock = sb_a.connect(dialled(port));
    let mut post_host_conn = accept_conn(&listener);
    sb_a.send_all(post_sock, b"hello-after!");
    let mut after_buf = [0u8; 12];
    post_host_conn.read_exact(&mut after_buf).unwrap();
    assert_eq!(&after_buf, b"hello-after!");
    post_host_conn.write_all(b"reply-after!").unwrap();
    assert_eq!(sb_a.recv_exact(post_sock, 12), b"reply-after!");
    post_host_conn.shutdown(Shutdown::Both).ok();
    sb_a.close(post_sock);

    wait_until("post-rollback TCP flow to close cleanly", || {
        world.uplink.stats().tcp_open == 0
    });
}

#[test]
fn in_place_rollback_with_new_nic_preserves_identity_and_routes_on_replacement_ring() {
    let world = RollbackWorld::new();
    let job_a = JobId::new(1, 201);
    let job_b = JobId::new(1, 202);

    let (sb_a_old, ipv6_a, block_a) = world.spawn_sandbox(job_a, 100, 3072, 64);
    let (sb_b, ipv6_b, _block_b) = world.spawn_sandbox(job_b, 200, 4096, 64);

    let mesh_membership = MeshMemberships::named(&[(MESH_ID, "appmesh")]).unwrap();
    world
        .switch
        .set_mesh_memberships(job_a, ENV_ID, mesh_membership.clone())
        .expect("set mesh A");
    world
        .switch
        .set_mesh_memberships(job_b, ENV_ID, mesh_membership)
        .expect("set mesh B");

    let activity_a = world
        .switch
        .sandbox_activity_handle(job_a)
        .expect("activity handle A");

    exchange_mesh_udp(&sb_a_old, ipv6_a, &sb_b, ipv6_b, 7101, b"before-swap");

    // Reopen a brand-new SharedMemNicPort + guest NetStack for the rolled-back sandbox A.
    let (new_port, new_warden_nic) = SharedMemNicPort::pair().expect("replacement shm nic pair");
    let sb_a_new = build_guest_sandbox(job_a, new_warden_nic, 3072, 64);

    let report = world
        .switch
        .rollback_sandbox_in_place(
            job_a,
            SandboxRollbackOptions {
                new_nic: Some(Arc::new(new_port) as Arc<dyn NicPort>),
                drain_tx_ring: true,
            },
        )
        .expect("rollback with new_nic");
    drop(sb_a_old);

    assert!(report.nic_swapped);
    assert_eq!(report.ipv6, ipv6_a);
    assert_eq!(report.egress_blocks_preserved, 1);
    assert_eq!(report.mesh_count_preserved, 1);
    assert!(activity_a.is_registered());
    assert!(
        world
            .switch
            .attached_sandbox_metadata()
            .contains(&(job_a, vec![block_a]))
    );

    // Post-rollback mesh traffic and host TCP egress work immediately on the replacement NIC.
    exchange_mesh_udp(&sb_a_new, ipv6_a, &sb_b, ipv6_b, 7102, b"after-swap-a-to-b");
    exchange_mesh_udp(&sb_b, ipv6_b, &sb_a_new, ipv6_a, 7103, b"after-swap-b-to-a");

    let (listener, port) = host_listener();
    let sock = sb_a_new.connect(dialled(port));
    let mut host_conn = accept_conn(&listener);
    sb_a_new.send_all(sock, b"swap-tcp");
    let mut tcp_buf = [0u8; 8];
    host_conn.read_exact(&mut tcp_buf).unwrap();
    assert_eq!(&tcp_buf, b"swap-tcp");
    host_conn.write_all(b"swap-ok!").unwrap();
    assert_eq!(sb_a_new.recv_exact(sock, 8), b"swap-ok!");
    sb_a_new.close(sock);

    // Ensure the replacement pump actually processed frames.
    assert!(sb_a_new.driver.rx_frames.load(Ordering::Relaxed) > 0);
    assert!(sb_a_new.driver.tx_frames.load(Ordering::Relaxed) > 0);
}
