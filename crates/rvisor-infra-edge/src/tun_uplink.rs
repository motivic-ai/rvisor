//! Stateless raw L3 TUN uplink for the regional edge router (`EdgeTunNode`).
//!
//! Bridges raw L3 IPv4/IPv6 packets between a Linux kernel `TUN` device (`IFF_TUN | IFF_NO_PI`)
//! and worker switches over RVTN v2 authenticated UDP tunnels using [`EdgeRouter`].
//!
//! **Zero per-flow state**: `EdgeTunNode` holds no connection table and no TCP/UDP flow state.
//! Every inbound packet from the TUN device is routed solely by [`EdgeRouter::route_internet_packet_fast`]
//! using its [`PortBlockLookup`] (e.g. `ReplicatedPortBlockLookup`) and [`LocationLookup`] directory.
//! Live-moving a sandbox from Worker A to Worker B requires updating only its location directory
//! / `PlacementEpoch`; `EdgeTunNode` requires zero connection migration.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::packet::{Ipv4TransportInfo, ParsedPacket, parse_ip_packet};
use crate::router::{LookupResult, PortBlockLookup};
use rvisor_protocol::JobId;

/// Default TUN interface MTU (standard Ethernet L3 payload).
pub const DEFAULT_TUN_MTU: usize = 1500;

/// Configuration for spawning an [`EdgeTunNode`].
#[derive(Clone)]
pub struct EdgeTunConfig {
    /// Optional Linux TUN interface name (e.g. `"tun0"`). When `None`, the kernel assigns
    /// a unique name such as `tun0`, `tun1`, etc.
    pub tun_name: Option<String>,
    /// Bind address for the worker-facing RVTN v2 UDP tunnel socket (use `127.0.0.1:0` in tests).
    pub tunnel_bind: SocketAddr,
    /// Bind address for the optional L10 inter-region encrypted UDP socket.
    pub inter_region_bind: SocketAddr,
    /// Requested TUN interface MTU (default [`DEFAULT_TUN_MTU`], `1500`).
    pub mtu: usize,
    /// Bring the TUN interface administratively UP on creation (`IFF_UP`).
    pub bring_up: bool,
    /// Optional outbound egress ownership check: when set, every outbound IPv4 packet from a
    /// worker switch must match a `(src_ip, src_port / icmp_id)` port block owned by the frame's
    /// `JobId` (unless `src_ip` is listed in `local_dedicated_ipv4s`) before it is injected into
    /// the TUN device. Spoofed or unowned packets are dropped and counted in
    /// [`EdgeTunStatsSnapshot::spoof_or_unowned_drops`].
    pub outbound_port_block_lookup: Option<Arc<dyn PortBlockLookup>>,
    /// Dedicated public IPv4 addresses exempt from shared port-block ownership checks on outbound.
    pub local_dedicated_ipv4s: HashSet<Ipv4Addr>,
}

impl EdgeTunConfig {
    /// Create a default configuration binding ephemeral loopback UDP ports and a kernel-named TUN.
    pub fn loopback_ephemeral() -> Self {
        Self {
            tun_name: None,
            tunnel_bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            inter_region_bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            mtu: DEFAULT_TUN_MTU,
            bring_up: true,
            outbound_port_block_lookup: None,
            local_dedicated_ipv4s: HashSet::new(),
        }
    }
}

/// Point-in-time snapshot of [`EdgeTunNode`] atomic packet counters.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EdgeTunStatsSnapshot {
    /// Raw IP packets read from the Linux TUN device (internet -> edge).
    pub tun_rx_packets: u64,
    /// Raw IP packets read from the Linux TUN device and dropped by [`EdgeRouter`]
    /// (e.g., unsolicited kernel IPv6 multicast/RS, unknown destination, or unowned port block).
    pub tun_rx_drops: u64,
    /// Raw IP packets written to the Linux TUN device (edge -> internet).
    pub tun_tx_packets: u64,
    /// Errors encountered while writing raw IP packets to the Linux TUN device.
    pub tun_tx_errors: u64,
    /// RVTN v2 datagrams received on the worker UDP tunnel socket.
    pub tunnel_rx_packets: u64,
    /// RVTN v2 datagrams sent to worker switches over the UDP tunnel socket.
    pub tunnel_tx_packets: u64,
    /// Outbound worker frames dropped due to spoofed/unowned egress port blocks or failed auth.
    pub spoof_or_unowned_drops: u64,
}

#[derive(Default)]
struct EdgeTunStats {
    tun_rx_packets: AtomicU64,
    tun_rx_drops: AtomicU64,
    tun_tx_packets: AtomicU64,
    tun_tx_errors: AtomicU64,
    tunnel_rx_packets: AtomicU64,
    tunnel_tx_packets: AtomicU64,
    spoof_or_unowned_drops: AtomicU64,
}

impl EdgeTunStats {
    fn snapshot(&self) -> EdgeTunStatsSnapshot {
        EdgeTunStatsSnapshot {
            tun_rx_packets: self.tun_rx_packets.load(Ordering::Relaxed),
            tun_rx_drops: self.tun_rx_drops.load(Ordering::Relaxed),
            tun_tx_packets: self.tun_tx_packets.load(Ordering::Relaxed),
            tun_tx_errors: self.tun_tx_errors.load(Ordering::Relaxed),
            tunnel_rx_packets: self.tunnel_rx_packets.load(Ordering::Relaxed),
            tunnel_tx_packets: self.tunnel_tx_packets.load(Ordering::Relaxed),
            spoof_or_unowned_drops: self.spoof_or_unowned_drops.load(Ordering::Relaxed),
        }
    }
}

/// Validate that an outbound raw IP packet from `sender_job_id` is authorized to emit from
/// its claimed `(src_ip, src_port / icmp_id)` according to `port_block_lookup`.
pub fn validate_outbound_egress_ownership(
    sender_job_id: JobId,
    raw_packet: &[u8],
    port_block_lookup: &dyn PortBlockLookup,
    local_dedicated_ipv4s: &HashSet<Ipv4Addr>,
) -> bool {
    let Ok(parsed) = parse_ip_packet(raw_packet) else {
        return false;
    };
    match parsed {
        ParsedPacket::Ipv4 {
            src_ip, transport, ..
        } => {
            if local_dedicated_ipv4s.contains(&src_ip) {
                return true;
            }
            let src_port_or_id = match transport {
                Ipv4TransportInfo::Ports { src_port, .. } => src_port,
                Ipv4TransportInfo::IcmpEcho { id, .. } => id,
                Ipv4TransportInfo::IcmpError { .. }
                | Ipv4TransportInfo::NonFirstFragment { .. }
                | Ipv4TransportInfo::Other { .. } => return false,
            };
            matches!(
                port_block_lookup.lookup_port_block(src_ip, src_port_or_id),
                LookupResult::Found(owner) if owner == sender_job_id
            )
        }
        ParsedPacket::Ipv6 { .. } => true,
    }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::collections::HashSet;
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use rvisor_protocol::{JobId, WorkerId};
    use tappers::linux::Tun;
    use tappers::{DeviceState, Interface};

    use crate::router::{
        EdgeRouter, EdgeRouterMetrics, FastRouteOutcome, PortBlockLookup, RouteAction,
        SandboxLocation, WorkerControlAction, configure_udp_socket_buffers,
    };
    use crate::tunnel::TunnelHeader;

    use super::{
        EdgeTunConfig, EdgeTunStats, EdgeTunStatsSnapshot, validate_outbound_egress_ownership,
    };

    const RX_BUF_LEN: usize = 65_536;
    const TUN_WRITE_MAX_RETRIES: usize = 32;

    /// Stateless Linux raw L3 TUN uplink driving an [`EdgeRouter`].
    ///
    /// Spawns two lightweight OS threads:
    /// - **Outbound (`rvisor-edge-tun-out`)**: receives RVTN v2 UDP datagrams from worker switches,
    ///   verifies them through [`EdgeRouter::handle_worker_frame`] (plus optional outbound
    ///   port-block ownership validation), and writes raw L3 IP packets directly to the TUN device.
    /// - **Inbound (`rvisor-edge-tun-in`)**: reads raw L3 IP packets from the TUN device
    ///   (`IFF_TUN | IFF_NO_PI`), resolves destination sandbox and current worker via
    ///   [`EdgeRouter::route_internet_packet_fast`], and transmits RVTN v2 HMAC-authenticated
    ///   datagrams to the target worker switch.
    ///
    /// Cleanly stops and joins both threads on [`Self::shutdown`] or [`Drop`].
    pub struct EdgeTunNode {
        router: Arc<Mutex<EdgeRouter>>,
        tun: Arc<Tun>,
        tun_name: String,
        tunnel_sock: Arc<UdpSocket>,
        inter_region_sock: Arc<UdpSocket>,
        tunnel_addr: SocketAddr,
        inter_region_addr: SocketAddr,
        effective_tunnel_bufs: (usize, usize),
        stats: Arc<EdgeTunStats>,
        stop: Arc<AtomicBool>,
        handles: Vec<JoinHandle<()>>,
    }

    impl EdgeTunNode {
        /// Create (or attach to) a Linux TUN device according to `config`, bind the RVTN v2
        /// UDP tunnel socket (configured with 4 MiB socket buffers from `router`), and start
        /// the inbound and outbound forwarding threads.
        pub fn spawn(router: EdgeRouter, config: EdgeTunConfig) -> io::Result<Self> {
            let tun = match &config.tun_name {
                Some(name) => {
                    let iface = Interface::new(name.as_str())?;
                    Tun::new_named(iface)?
                }
                None => Tun::new()?,
            };
            if config.mtu > 0 {
                tun.set_mtu(config.mtu)?;
            }
            if config.bring_up {
                tun.set_state(DeviceState::Up)?;
            }
            Self::spawn_with_tun(router, tun, config)
        }

        /// Spawn an [`EdgeTunNode`] around a pre-created Linux [`tappers::linux::Tun`] device.
        pub fn spawn_with_tun(
            router: EdgeRouter,
            tun: Tun,
            config: EdgeTunConfig,
        ) -> io::Result<Self> {
            tun.set_nonblocking(true)?;
            let tun_name = tun.name()?.name().to_string_lossy().into_owned();

            let (req_recv_buf, req_send_buf) = router.udp_socket_buffer_sizes();
            let tunnel_sock = UdpSocket::bind(config.tunnel_bind)?;
            let inter_region_sock = UdpSocket::bind(config.inter_region_bind)?;

            let effective_tunnel_bufs =
                configure_udp_socket_buffers(&tunnel_sock, req_recv_buf, req_send_buf);
            let _ = configure_udp_socket_buffers(&inter_region_sock, req_recv_buf, req_send_buf);

            tunnel_sock.set_read_timeout(Some(Duration::from_millis(25)))?;
            inter_region_sock.set_read_timeout(Some(Duration::from_millis(25)))?;

            let tunnel_addr = tunnel_sock.local_addr()?;
            let inter_region_addr = inter_region_sock.local_addr()?;

            let router = Arc::new(Mutex::new(router));
            let tun = Arc::new(tun);
            let tunnel_sock = Arc::new(tunnel_sock);
            let inter_region_sock = Arc::new(inter_region_sock);
            let stats = Arc::new(EdgeTunStats::default());
            let stop = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::with_capacity(2);

            // 1. Outbound thread: Worker RVTN v2 UDP -> EdgeRouter -> TUN.
            {
                let router_bg = Arc::clone(&router);
                let tun_bg = Arc::clone(&tun);
                let tun_sock_bg = Arc::clone(&tunnel_sock);
                let ir_sock_bg = Arc::clone(&inter_region_sock);
                let stats_bg = Arc::clone(&stats);
                let stop_bg = Arc::clone(&stop);
                let outbound_guard: Option<(Arc<dyn PortBlockLookup>, HashSet<Ipv4Addr>)> = config
                    .outbound_port_block_lookup
                    .map(|l| (l, config.local_dedicated_ipv4s));

                let h = thread::Builder::new()
                    .name("rvisor-edge-tun-out".into())
                    .spawn(move || {
                        let mut rx_buf = [0u8; RX_BUF_LEN];
                        while !stop_bg.load(Ordering::Acquire) {
                            let n = match tun_sock_bg.recv_from(&mut rx_buf) {
                                Ok((n, _src)) => n,
                                Err(e) if is_retryable_err(&e) => continue,
                                Err(_) => break,
                            };
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            if n == 0 {
                                continue;
                            }
                            stats_bg.tunnel_rx_packets.fetch_add(1, Ordering::Relaxed);

                            let frame = &rx_buf[..n];
                            let now = Instant::now();
                            let action = {
                                let mut guard = router_bg.lock().unwrap();
                                guard.handle_worker_frame(frame, now)
                            };

                            match action {
                                WorkerControlAction::EmitToInternet { payload } => {
                                    if let Some((ref lookup, ref dedicated_v4)) = outbound_guard {
                                        let sender_job_id =
                                            TunnelHeader::decode(frame).ok().map(|h| h.job_id);
                                        let allowed = sender_job_id.is_some_and(|jid| {
                                            validate_outbound_egress_ownership(
                                                jid,
                                                &payload,
                                                lookup.as_ref(),
                                                dedicated_v4,
                                            )
                                        });
                                        if !allowed {
                                            stats_bg
                                                .spoof_or_unowned_drops
                                                .fetch_add(1, Ordering::Relaxed);
                                            continue;
                                        }
                                    }
                                    match write_tun_packet(&tun_bg, &payload) {
                                        Ok(_) => {
                                            stats_bg.tun_tx_packets.fetch_add(1, Ordering::Relaxed);
                                        }
                                        Err(_) => {
                                            stats_bg.tun_tx_errors.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                }
                                WorkerControlAction::MovedApplied {
                                    released_actions, ..
                                } => {
                                    for act in released_actions {
                                        dispatch_route_action(
                                            &act,
                                            &tun_sock_bg,
                                            &ir_sock_bg,
                                            &stats_bg,
                                        );
                                    }
                                }
                                WorkerControlAction::HairpinToOriginRegion {
                                    peer_edge_addr,
                                    frame,
                                    ..
                                } => {
                                    let _ = ir_sock_bg.send_to(&frame, peer_edge_addr);
                                }
                                WorkerControlAction::Dropped(_) => {
                                    stats_bg
                                        .spoof_or_unowned_drops
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                                WorkerControlAction::UnknownSandboxEvicted { .. }
                                | WorkerControlAction::IgnoredStaleEpoch => {}
                            }
                        }
                    })?;
                handles.push(h);
            }

            // 2. Inbound thread: TUN -> EdgeRouter -> Worker RVTN v2 UDP.
            {
                let router_bg = Arc::clone(&router);
                let tun_bg = Arc::clone(&tun);
                let tun_sock_bg = Arc::clone(&tunnel_sock);
                let ir_sock_bg = Arc::clone(&inter_region_sock);
                let stats_bg = Arc::clone(&stats);
                let stop_bg = Arc::clone(&stop);

                let h = thread::Builder::new()
                    .name("rvisor-edge-tun-in".into())
                    .spawn(move || {
                        let mut rx_buf = [0u8; RX_BUF_LEN];
                        let mut tx_buf = Vec::with_capacity(2048);
                        let mut idle_iters = 0u32;

                        while !stop_bg.load(Ordering::Acquire) {
                            match tun_bg.recv(&mut rx_buf) {
                                Ok(0) => continue,
                                Ok(n) => {
                                    idle_iters = 0;
                                    stats_bg.tun_rx_packets.fetch_add(1, Ordering::Relaxed);
                                    let now = Instant::now();
                                    let outcome = {
                                        let mut guard = router_bg.lock().unwrap();
                                        guard.route_internet_packet_fast(
                                            &rx_buf[..n],
                                            now,
                                            &mut tx_buf,
                                        )
                                    };
                                    match outcome {
                                        FastRouteOutcome::ForwardToWorker {
                                            worker_addr, ..
                                        } => {
                                            if tun_sock_bg.send_to(&tx_buf, worker_addr).is_ok() {
                                                stats_bg
                                                    .tunnel_tx_packets
                                                    .fetch_add(1, Ordering::Relaxed);
                                            }
                                        }
                                        FastRouteOutcome::HairpinToRegion {
                                            peer_edge_addr,
                                            ..
                                        } => {
                                            let _ = ir_sock_bg.send_to(&tx_buf, peer_edge_addr);
                                        }
                                        FastRouteOutcome::Held(_) => {}
                                        FastRouteOutcome::Dropped(_) => {
                                            stats_bg.tun_rx_drops.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                }
                                Err(e) if is_retryable_err(&e) => {
                                    // Flush any cold-lookup held packets while idle.
                                    let released = {
                                        let mut guard = router_bg.lock().unwrap();
                                        if guard.held_packet_count() > 0 {
                                            guard.poll_pending_holds(Instant::now())
                                        } else {
                                            Vec::new()
                                        }
                                    };
                                    for act in released {
                                        dispatch_route_action(
                                            &act,
                                            &tun_sock_bg,
                                            &ir_sock_bg,
                                            &stats_bg,
                                        );
                                    }

                                    idle_iters = idle_iters.saturating_add(1);
                                    if idle_iters < 32 {
                                        thread::yield_now();
                                    } else if idle_iters < 128 {
                                        thread::sleep(Duration::from_micros(100));
                                    } else {
                                        thread::sleep(Duration::from_millis(1));
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    })?;
                handles.push(h);
            }

            Ok(Self {
                router,
                tun,
                tun_name,
                tunnel_sock,
                inter_region_sock,
                tunnel_addr,
                inter_region_addr,
                effective_tunnel_bufs,
                stats,
                stop,
                handles,
            })
        }

        /// Name of the attached Linux TUN interface (e.g. `"tun0"`).
        pub fn tun_name(&self) -> &str {
            &self.tun_name
        }

        /// Borrow the underlying Linux [`tappers::linux::Tun`] device (e.g. to configure
        /// addresses or inspect MTU).
        pub fn tun(&self) -> &Tun {
            &self.tun
        }

        /// Bound local address of the worker-facing RVTN v2 UDP tunnel socket.
        pub fn tunnel_addr(&self) -> SocketAddr {
            self.tunnel_addr
        }

        /// Bound local address of the L10 inter-region UDP socket.
        pub fn inter_region_addr(&self) -> SocketAddr {
            self.inter_region_addr
        }

        /// Kernel-reported `(effective_recv_bytes, effective_send_bytes)` on the tunnel UDP socket.
        pub fn effective_tunnel_socket_buffer_sizes(&self) -> (usize, usize) {
            self.effective_tunnel_bufs
        }

        /// Return a snapshot of atomic TUN/tunnel packet counters.
        pub fn stats(&self) -> EdgeTunStatsSnapshot {
            self.stats.snapshot()
        }

        /// Return a snapshot of the underlying [`EdgeRouterMetrics`].
        pub fn router_metrics(&self) -> EdgeRouterMetrics {
            self.router.lock().unwrap().metrics()
        }

        /// Return the currently cached [`SandboxLocation`] for `job_id`, if valid and unexpired.
        pub fn cached_location(&self, job_id: JobId) -> Option<SandboxLocation> {
            self.router
                .lock()
                .unwrap()
                .cached_location(job_id, Instant::now())
                .cloned()
        }

        /// Update the router's monotonic-epoch [`SandboxLocation`] cache directly.
        pub fn update_location_cache(&self, loc: SandboxLocation) -> bool {
            self.router
                .lock()
                .unwrap()
                .update_location_cache(loc, Instant::now())
        }

        /// Evict all cached sandbox locations pointing to a departed worker.
        pub fn on_worker_departed(&self, worker_id: WorkerId) -> usize {
            self.router.lock().unwrap().on_worker_departed(worker_id)
        }

        /// Stop both forwarding threads and join them cleanly.
        pub fn shutdown(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = self
                .tunnel_sock
                .send_to(&[], loopback_wakeup_addr(self.tunnel_addr));
            let _ = self
                .inter_region_sock
                .send_to(&[], loopback_wakeup_addr(self.inter_region_addr));
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    impl Drop for EdgeTunNode {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    fn write_tun_packet(tun: &Tun, packet: &[u8]) -> io::Result<usize> {
        for _ in 0..TUN_WRITE_MAX_RETRIES {
            match tun.send(packet) {
                Ok(n) => return Ok(n),
                Err(e) if is_retryable_err(&e) => {
                    thread::yield_now();
                }
                Err(e) => return Err(e),
            }
        }
        tun.send(packet)
    }

    fn is_retryable_err(err: &io::Error) -> bool {
        matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        )
    }

    fn loopback_wakeup_addr(addr: SocketAddr) -> SocketAddr {
        match addr {
            SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port())
            }
            SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), v6.port())
            }
            other => other,
        }
    }

    fn dispatch_route_action(
        action: &RouteAction,
        tunnel_sock: &UdpSocket,
        inter_region_sock: &UdpSocket,
        stats: &EdgeTunStats,
    ) {
        match action {
            RouteAction::ForwardToWorker {
                worker_addr, frame, ..
            } => {
                if tunnel_sock.send_to(frame, worker_addr).is_ok() {
                    stats.tunnel_tx_packets.fetch_add(1, Ordering::Relaxed);
                }
            }
            RouteAction::HairpinToRegion {
                peer_edge_addr,
                frame,
                ..
            } => {
                let _ = inter_region_sock.send_to(frame, peer_edge_addr);
            }
            RouteAction::Held { .. } => {}
            RouteAction::Dropped(_) => {
                stats.tun_rx_drops.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_impl::EdgeTunNode;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::build_ipv4_tcp_packet;
    use crate::router::InMemoryDirectory;

    #[test]
    fn outbound_egress_ownership_accepts_owner_and_rejects_spoof() {
        let dir = InMemoryDirectory::new(1024, 64);
        let pub_ip = Ipv4Addr::new(198, 51, 100, 10);
        let remote_ip = Ipv4Addr::new(198, 51, 100, 1);
        let job_a = JobId::new(1, 1);
        let job_b = JobId::new(1, 2);

        dir.set_port_block(pub_ip, 0, LookupResult::Found(job_a)); // 1024..1088
        dir.set_port_block(pub_ip, 1, LookupResult::Found(job_b)); // 1088..1152

        let dedicated = HashSet::new();

        // Legitimate packet from job_a using port 1025 in block 0.
        let ok_pkt = build_ipv4_tcp_packet(pub_ip, remote_ip, 1025, 8080, 1, 0, 0x02, &[]);
        assert!(validate_outbound_egress_ownership(
            job_a, &ok_pkt, &dir, &dedicated
        ));

        // Foreign port block (block 1 belongs to job_b, not job_a).
        let foreign_pkt = build_ipv4_tcp_packet(pub_ip, remote_ip, 1090, 8080, 1, 0, 0x02, &[]);
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &foreign_pkt,
            &dir,
            &dedicated
        ));

        // Unallocated port block (block 5).
        let unalloc_pkt = build_ipv4_tcp_packet(pub_ip, remote_ip, 1400, 8080, 1, 0, 0x02, &[]);
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &unalloc_pkt,
            &dir,
            &dedicated
        ));

        // Unallocated IP.
        let unalloc_ip_pkt = build_ipv4_tcp_packet(
            Ipv4Addr::new(198, 51, 100, 99),
            remote_ip,
            1025,
            8080,
            1,
            0,
            0x02,
            &[],
        );
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &unalloc_ip_pkt,
            &dir,
            &dedicated
        ));
    }
}
