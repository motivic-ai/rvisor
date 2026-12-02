//! Stateless raw L3 TUN uplink for the regional edge router (`EdgeTunNode`).
//!
//! Bridges raw L3 IPv4/IPv6 packets between a Linux kernel `TUN` device (`IFF_TUN | IFF_NO_PI`)
//! and worker switches over RVTN v2 authenticated UDP tunnels using [`EdgeRouter`].
//!
//! **Zero per-flow state**: `EdgeTunNode` holds no connection table and no TCP/UDP flow state.
//! Every inbound packet from the TUN device is checked first by
//! [`EdgeRouter::route_edge_ingress_packet_fast`] (when edge ingress is configured) and otherwise
//! routed by [`EdgeRouter::route_internet_packet_fast`] using its [`PortBlockLookup`] (e.g.
//! `ReplicatedPortBlockLookup`) and [`LocationLookup`] directory.
//! Live-moving a sandbox from Worker A to Worker B requires updating only its location directory
//! / `PlacementEpoch`; `EdgeTunNode` requires zero connection migration.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use crate::packet::{Ipv4TransportInfo, ParsedPacket, parse_ip_packet};
use crate::router::{DedicatedIpLookup, LookupResult, PortBlockLookup};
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
    /// Optional outbound egress ownership check: when set, every outbound IPv4/IPv6 packet from a
    /// worker switch must be authorized for the frame's `JobId` — either via
    /// `outbound_dedicated_ip_lookup` (exact dedicated IPv4/IPv6 owner match) or via a
    /// non-fragmented shared-egress `(src_ip, src_port / icmp_id)` port block owned by that
    /// `JobId` — before it is injected into the TUN device. Spoofed or unowned packets are
    /// dropped and counted in [`EdgeTunStatsSnapshot::spoof_or_unowned_drops`].
    pub outbound_port_block_lookup: Option<Arc<dyn PortBlockLookup>>,
    /// Optional dedicated public IPv4/IPv6 ownership directory consulted alongside
    /// `outbound_port_block_lookup` for outbound anti-spoofing validation.
    pub outbound_dedicated_ip_lookup: Option<Arc<dyn DedicatedIpLookup>>,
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
            outbound_dedicated_ip_lookup: None,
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
    /// Worker tunnel frames rejected by intra-region authentication.
    pub tunnel_auth_drops: u64,
    /// Outbound worker frames dropped due to spoofed/unowned egress port blocks or failed auth.
    pub spoof_or_unowned_drops: u64,
}

/// Validate that an outbound raw IP packet from `sender_job_id` is authorized to emit from
/// its claimed source IP (and source port / ICMP Echo ID for shared egress IPv4) according to
/// `dedicated_ip_lookup` and `port_block_lookup`.
pub fn validate_outbound_egress_ownership(
    sender_job_id: JobId,
    raw_packet: &[u8],
    port_block_lookup: &dyn PortBlockLookup,
    dedicated_ip_lookup: Option<&dyn DedicatedIpLookup>,
) -> bool {
    let Ok(parsed) = parse_ip_packet(raw_packet) else {
        return false;
    };
    match parsed {
        ParsedPacket::Ipv4 {
            src_ip,
            is_fragmented,
            transport,
            ..
        } => {
            if let Some(lookup) = dedicated_ip_lookup
                && matches!(
                    lookup.lookup_dedicated_ip(IpAddr::V4(src_ip)),
                    LookupResult::Found(owner) if owner == sender_job_id
                )
            {
                return true;
            }
            // Shared egress IPv4: reject all fragments (both MF=1, offset=0 first fragments and
            // offset > 0 non-first fragments).
            if is_fragmented {
                return false;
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
        ParsedPacket::Ipv6 { src_ip, .. } => {
            let Some(lookup) = dedicated_ip_lookup else {
                return false;
            };
            matches!(
                lookup.lookup_dedicated_ip(IpAddr::V6(src_ip)),
                LookupResult::Found(owner) if owner == sender_job_id
            )
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
    use std::os::fd::OwnedFd;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
    use rvisor_protocol::{JobId, WorkerId};
    use tappers::linux::Tun;
    use tappers::{DeviceState, Interface};

    use crate::router::{
        EdgeRouter, EdgeRouterMetrics, FastRouteOutcome, RouteAction, SandboxLocation,
        WorkerControlAction, configure_udp_socket_buffers, verify_worker_frame,
    };

    use super::{EdgeTunConfig, EdgeTunStatsSnapshot, validate_outbound_egress_ownership};

    const RX_BUF_LEN: usize = 65_536;
    const TUN_WRITE_MAX_RETRIES: usize = 32;
    const HOLD_POLL_TIMEOUT: Timespec = Timespec {
        tv_sec: 0,
        tv_nsec: 1_000_000, // 1 ms while cold-lookup holds are pending
    };

    #[derive(Default)]
    struct EdgeTunStats {
        tun_rx_packets: AtomicU64,
        tun_rx_drops: AtomicU64,
        tun_tx_packets: AtomicU64,
        tun_tx_errors: AtomicU64,
        tunnel_rx_packets: AtomicU64,
        tunnel_tx_packets: AtomicU64,
        tunnel_auth_drops: AtomicU64,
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
                tunnel_auth_drops: self.tunnel_auth_drops.load(Ordering::Relaxed),
                spoof_or_unowned_drops: self.spoof_or_unowned_drops.load(Ordering::Relaxed),
            }
        }
    }

    /// Stateless Linux raw L3 TUN uplink driving an [`EdgeRouter`].
    ///
    /// Spawns two lightweight OS threads:
    /// - **Outbound (`rvisor-edge-tun-out`)**: receives RVTN v2 UDP datagrams from worker switches,
    ///   verifies their RVTN v2 HMAC outside the router lock, routes them through [`EdgeRouter`]
    ///   (plus optional outbound egress ownership validation outside the lock), and writes raw L3
    ///   IP packets directly to the TUN device.
    /// - **Inbound (`rvisor-edge-tun-in`)**: waits via `poll(2)` on the TUN device (`IFF_TUN |
    ///   IFF_NO_PI`) and shutdown `eventfd`, drains all available raw L3 IP packets, resolves
    ///   destination sandbox and current worker via [`EdgeRouter::route_edge_ingress_packet_fast`]
    ///   first and then [`EdgeRouter::route_internet_packet_fast`], and transmits RVTN v2
    ///   HMAC-authenticated datagrams to the target worker switch.
    ///
    /// Cleanly stops and joins both threads on [`Self::shutdown`] or [`Drop`].
    pub struct EdgeTunNode {
        router: Arc<Mutex<EdgeRouter>>,
        tun: Arc<Tun>,
        tun_name: String,
        tunnel_sock: Arc<UdpSocket>,
        wake_fd: Arc<OwnedFd>,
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
            router
                .validate_config()
                .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
            tun.set_nonblocking(true)?;
            let tun_name = tun.name()?.name().to_string_lossy().into_owned();

            let (req_recv_buf, req_send_buf) = router.udp_socket_buffer_sizes();
            let tunnel_key = router.intra_region_key();
            let tunnel_sock = UdpSocket::bind(config.tunnel_bind)
                .map_err(|e| io::Error::new(e.kind(), format!("--tunnel-bind: {e}")))?;
            let inter_region_sock = UdpSocket::bind(config.inter_region_bind)?;

            let effective_tunnel_bufs =
                configure_udp_socket_buffers(&tunnel_sock, req_recv_buf, req_send_buf);
            let _ = configure_udp_socket_buffers(&inter_region_sock, req_recv_buf, req_send_buf);

            tunnel_sock.set_read_timeout(Some(Duration::from_millis(25)))?;

            let tunnel_addr = tunnel_sock.local_addr()?;
            let inter_region_addr = inter_region_sock.local_addr()?;

            let wake_fd = Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?);
            let router = Arc::new(Mutex::new(router));
            let tun = Arc::new(tun);
            let tunnel_sock = Arc::new(tunnel_sock);
            let inter_region_sock = Arc::new(inter_region_sock);
            let stats = Arc::new(EdgeTunStats::default());
            let stop = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::with_capacity(2);

            // 1. Outbound thread: Worker RVTN v2 UDP -> HMAC verify -> EdgeRouter -> TUN.
            {
                let router_bg = Arc::clone(&router);
                let tun_bg = Arc::clone(&tun);
                let tun_sock_bg = Arc::clone(&tunnel_sock);
                let ir_sock_bg = Arc::clone(&inter_region_sock);
                let stats_bg = Arc::clone(&stats);
                let stop_bg = Arc::clone(&stop);
                let outbound_guard = config
                    .outbound_port_block_lookup
                    .map(|l| (l, config.outbound_dedicated_ip_lookup));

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
                            // Verify RVTN v2 HMAC and decode TunnelHeader OUTSIDE router_bg.lock().
                            let (hdr, verified_payload) =
                                match verify_worker_frame(frame, tunnel_key.as_ref()) {
                                    Ok(v) => v,
                                    Err(reason) => {
                                        if reason
                                            == crate::router::DropReason::IntraRegionAuthFailed
                                        {
                                            stats_bg
                                                .tunnel_auth_drops
                                                .fetch_add(1, Ordering::Relaxed);
                                        }
                                        stats_bg
                                            .spoof_or_unowned_drops
                                            .fetch_add(1, Ordering::Relaxed);
                                        continue;
                                    }
                                };
                            let sender_job_id = hdr.job_id;

                            let now = Instant::now();
                            let action = {
                                let mut guard = router_bg.lock().unwrap();
                                guard.handle_verified_worker_frame(hdr, verified_payload, now)
                            };

                            match action {
                                WorkerControlAction::EmitToInternet { payload } => {
                                    if let Some((ref lookup, ref dedicated)) = outbound_guard
                                        && !validate_outbound_egress_ownership(
                                            sender_job_id,
                                            &payload,
                                            lookup.as_ref(),
                                            dedicated.as_deref(),
                                        )
                                    {
                                        stats_bg
                                            .spoof_or_unowned_drops
                                            .fetch_add(1, Ordering::Relaxed);
                                        continue;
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
                                WorkerControlAction::EmitEdgeIngressReply { payload } => {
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

            // 2. Inbound thread: poll(TUN, wake_fd) -> drain -> EdgeRouter -> Worker RVTN v2 UDP.
            {
                let router_bg = Arc::clone(&router);
                let tun_bg = Arc::clone(&tun);
                let wake_fd_bg = Arc::clone(&wake_fd);
                let tun_sock_bg = Arc::clone(&tunnel_sock);
                let ir_sock_bg = Arc::clone(&inter_region_sock);
                let stats_bg = Arc::clone(&stats);
                let stop_bg = Arc::clone(&stop);

                let h = thread::Builder::new()
                    .name("rvisor-edge-tun-in".into())
                    .spawn(move || {
                        let mut rx_buf = [0u8; RX_BUF_LEN];
                        let mut tx_buf = Vec::with_capacity(2048);

                        'outer: while !stop_bg.load(Ordering::Acquire) {
                            // Drain all immediately available packets from the non-blocking TUN fd.
                            loop {
                                if stop_bg.load(Ordering::Acquire) {
                                    break 'outer;
                                }
                                match tun_bg.recv(&mut rx_buf) {
                                    Ok(0) => continue,
                                    Ok(n) => {
                                        stats_bg.tun_rx_packets.fetch_add(1, Ordering::Relaxed);
                                        let now = Instant::now();
                                        let outcome = {
                                            let mut guard = router_bg.lock().unwrap();
                                            guard
                                                .route_edge_ingress_packet_fast(
                                                    &rx_buf[..n],
                                                    now,
                                                    &mut tx_buf,
                                                )
                                                .unwrap_or_else(|| {
                                                    guard.route_internet_packet_fast(
                                                        &rx_buf[..n],
                                                        now,
                                                        &mut tx_buf,
                                                    )
                                                })
                                        };
                                        match outcome {
                                            FastRouteOutcome::ForwardToWorker {
                                                worker_addr,
                                                ..
                                            } => {
                                                if tun_sock_bg.send_to(&tx_buf, worker_addr).is_ok()
                                                {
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
                                                stats_bg
                                                    .tun_rx_drops
                                                    .fetch_add(1, Ordering::Relaxed);
                                            }
                                        }
                                    }
                                    Err(e) if is_retryable_err(&e) => break,
                                    Err(_) => break 'outer,
                                }
                            }

                            // Flush any cold-lookup held packets once the TUN queue is drained.
                            let (released, has_holds) = {
                                let mut guard = router_bg.lock().unwrap();
                                let released = if guard.held_packet_count() > 0 {
                                    guard.poll_pending_holds(Instant::now())
                                } else {
                                    Vec::new()
                                };
                                (released, guard.held_packet_count() > 0)
                            };
                            for act in released {
                                dispatch_route_action(&act, &tun_sock_bg, &ir_sock_bg, &stats_bg);
                            }

                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }

                            // Park in poll(2) until a TUN packet arrives or shutdown() signals
                            // wake_fd (0% idle CPU, immediate wakeup latency). Use a 1 ms timeout
                            // only while cold-lookup holds are pending.
                            let mut poll_fds = [
                                PollFd::new(&*tun_bg, PollFlags::IN),
                                PollFd::new(&*wake_fd_bg, PollFlags::IN),
                            ];
                            let timeout = if has_holds {
                                Some(&HOLD_POLL_TIMEOUT)
                            } else {
                                None
                            };
                            match poll(&mut poll_fds, timeout) {
                                Ok(_) => {}
                                Err(rustix::io::Errno::INTR) => continue,
                                Err(_) => break,
                            }
                        }
                    });
                match h {
                    Ok(h) => handles.push(h),
                    Err(e) => {
                        stop.store(true, Ordering::Release);
                        for handle in handles {
                            let _ = handle.join();
                        }
                        return Err(e);
                    }
                }
            }

            Ok(Self {
                router,
                tun,
                tun_name,
                tunnel_sock,
                wake_fd,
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
            let _ = rustix::io::write(&*self.wake_fd, &1u64.to_ne_bytes());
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
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;
    use crate::packet::{
        ICMP_CODE_FRAG_NEEDED, ICMP_DEST_UNREACHABLE, ICMP_ECHO_REPLY, ICMP_ECHO_REQUEST,
        IPPROTO_TCP, IPPROTO_UDP, build_ipv4_icmp_echo, build_ipv4_icmp_error, build_ipv4_packet,
        build_ipv4_tcp_packet, build_ipv4_udp_packet, build_ipv6_packet,
    };
    use crate::router::InMemoryDirectory;

    #[test]
    fn outbound_shared_ipv4_tcp_udp_icmp_ownership() {
        let dir = InMemoryDirectory::new(1024, 64);
        let pub_ip = Ipv4Addr::new(198, 51, 100, 10);
        let remote_ip = Ipv4Addr::new(198, 51, 100, 1);
        let job_a = JobId::new(1, 1);
        let job_b = JobId::new(1, 2);

        dir.set_port_block(pub_ip, 0, LookupResult::Found(job_a)); // 1024..1088
        dir.set_port_block(pub_ip, 1, LookupResult::Found(job_b)); // 1088..1152

        // TCP: owned vs foreign vs unallocated port vs unallocated IP.
        let tcp_ok = build_ipv4_tcp_packet(pub_ip, remote_ip, 1025, 8080, 1, 0, 0x02, &[]);
        assert!(validate_outbound_egress_ownership(
            job_a, &tcp_ok, &dir, None
        ));

        let tcp_foreign = build_ipv4_tcp_packet(pub_ip, remote_ip, 1090, 8080, 1, 0, 0x02, &[]);
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &tcp_foreign,
            &dir,
            None
        ));

        let tcp_unalloc = build_ipv4_tcp_packet(pub_ip, remote_ip, 1400, 8080, 1, 0, 0x02, &[]);
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &tcp_unalloc,
            &dir,
            None
        ));

        let tcp_unalloc_ip = build_ipv4_tcp_packet(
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
            &tcp_unalloc_ip,
            &dir,
            None
        ));

        // UDP: owned vs foreign vs unallocated.
        let udp_ok = build_ipv4_udp_packet(pub_ip, remote_ip, 1030, 53, b"dns");
        assert!(validate_outbound_egress_ownership(
            job_a, &udp_ok, &dir, None
        ));

        let udp_foreign = build_ipv4_udp_packet(pub_ip, remote_ip, 1095, 53, b"dns");
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &udp_foreign,
            &dir,
            None
        ));

        let udp_unalloc = build_ipv4_udp_packet(pub_ip, remote_ip, 1500, 53, b"dns");
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &udp_unalloc,
            &dir,
            None
        ));

        // ICMP Echo Request & Reply: owned vs foreign vs unallocated.
        let icmp_req_ok =
            build_ipv4_icmp_echo(pub_ip, remote_ip, ICMP_ECHO_REQUEST, 1040, 1, b"ping");
        assert!(validate_outbound_egress_ownership(
            job_a,
            &icmp_req_ok,
            &dir,
            None
        ));

        let icmp_rep_ok =
            build_ipv4_icmp_echo(pub_ip, remote_ip, ICMP_ECHO_REPLY, 1040, 1, b"pong");
        assert!(validate_outbound_egress_ownership(
            job_a,
            &icmp_rep_ok,
            &dir,
            None
        ));

        let icmp_foreign =
            build_ipv4_icmp_echo(pub_ip, remote_ip, ICMP_ECHO_REQUEST, 1100, 1, b"ping");
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &icmp_foreign,
            &dir,
            None
        ));

        let icmp_unalloc =
            build_ipv4_icmp_echo(pub_ip, remote_ip, ICMP_ECHO_REQUEST, 1600, 1, b"ping");
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &icmp_unalloc,
            &dir,
            None
        ));
    }

    #[test]
    fn outbound_shared_ipv4_rejects_fragments_malformed_and_unknown_protocols() {
        let dir = InMemoryDirectory::new(1024, 64);
        let pub_ip = Ipv4Addr::new(198, 51, 100, 10);
        let remote_ip = Ipv4Addr::new(198, 51, 100, 1);
        let job_a = JobId::new(1, 1);

        dir.set_port_block(pub_ip, 0, LookupResult::Found(job_a)); // 1024..1088

        // IPv4 first fragment (MF=1, offset=0) with owned source port MUST be rejected on shared egress.
        let mut udp_hdr = Vec::new();
        udp_hdr.extend_from_slice(&1025u16.to_be_bytes());
        udp_hdr.extend_from_slice(&8080u16.to_be_bytes());
        udp_hdr.extend_from_slice(&32u16.to_be_bytes());
        udp_hdr.extend_from_slice(&0u16.to_be_bytes());
        let first_frag =
            build_ipv4_packet(pub_ip, remote_ip, IPPROTO_UDP, 0x1234, true, 0, &udp_hdr);
        assert!(
            !validate_outbound_egress_ownership(job_a, &first_frag, &dir, None),
            "IPv4 first fragment (MF=1, offset=0) must be rejected on shared egress"
        );

        // IPv4 non-first fragment (offset > 0) MUST be rejected on shared egress.
        let non_first_frag = build_ipv4_packet(
            pub_ip,
            remote_ip,
            IPPROTO_UDP,
            0x1234,
            false,
            185,
            &[0xaa; 32],
        );
        assert!(
            !validate_outbound_egress_ownership(job_a, &non_first_frag, &dir, None),
            "IPv4 non-first fragment (offset > 0) must be rejected on shared egress"
        );

        // Unknown IPv4 protocol (e.g. GRE = 47) MUST be rejected on shared egress.
        let unknown_proto = build_ipv4_packet(pub_ip, remote_ip, 47, 0x0001, false, 0, &[0u8; 16]);
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &unknown_proto,
            &dir,
            None
        ));

        // ICMP Error MUST be rejected on shared egress.
        let inner = build_ipv4_tcp_packet(pub_ip, remote_ip, 1025, 80, 1, 0, 0x02, &[]);
        let icmp_err = build_ipv4_icmp_error(
            pub_ip,
            remote_ip,
            ICMP_DEST_UNREACHABLE,
            ICMP_CODE_FRAG_NEEDED,
            1400,
            &inner,
        );
        assert!(!validate_outbound_egress_ownership(
            job_a, &icmp_err, &dir, None
        ));

        // Truncated / malformed packets MUST be rejected.
        assert!(!validate_outbound_egress_ownership(job_a, &[], &dir, None));
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &[0x45, 0x00, 0x00],
            &dir,
            None
        ));
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &[0x35; 20], // invalid IP version 3
            &dir,
            None
        ));
        // Truncated IPv4 TCP (only 2 bytes of L4 header).
        let trunc_tcp =
            build_ipv4_packet(pub_ip, remote_ip, IPPROTO_TCP, 1, false, 0, &[0x04, 0x01]);
        assert!(!validate_outbound_egress_ownership(
            job_a, &trunc_tcp, &dir, None
        ));
        // Truncated IPv6 header (< 40 bytes).
        assert!(!validate_outbound_egress_ownership(
            job_a,
            &[0x60; 20],
            &dir,
            Some(&dir)
        ));
    }

    #[test]
    fn outbound_dedicated_ipv4_owner_accepted_and_cross_tenant_spoof_rejected() {
        let dir = InMemoryDirectory::new(1024, 64);
        let ded_ip_a = Ipv4Addr::new(203, 0, 113, 10);
        let ded_ip_b = Ipv4Addr::new(203, 0, 113, 20);
        let remote_ip = Ipv4Addr::new(198, 51, 100, 1);
        let job_a = JobId::new(1, 1);
        let job_b = JobId::new(1, 2);

        dir.set_dedicated_ip(IpAddr::V4(ded_ip_a), LookupResult::Found(job_a));
        dir.set_dedicated_ip(IpAddr::V4(ded_ip_b), LookupResult::Found(job_b));

        // Owner job_a sending from its own dedicated IPv4 (any port, even fragmented) -> ACCEPTED.
        let ok_pkt = build_ipv4_tcp_packet(ded_ip_a, remote_ip, 443, 50000, 1, 0, 0x10, &[]);
        assert!(validate_outbound_egress_ownership(
            job_a,
            &ok_pkt,
            &dir,
            Some(&dir)
        ));
        let ok_frag = build_ipv4_packet(ded_ip_a, remote_ip, IPPROTO_UDP, 7, true, 0, &[0u8; 16]);
        assert!(validate_outbound_egress_ownership(
            job_a,
            &ok_frag,
            &dir,
            Some(&dir)
        ));

        // Cross-tenant spoofing: job_a sending with job_b's dedicated IPv4 -> REJECTED!
        let spoof_pkt = build_ipv4_tcp_packet(ded_ip_b, remote_ip, 443, 50000, 1, 0, 0x10, &[]);
        assert!(
            !validate_outbound_egress_ownership(job_a, &spoof_pkt, &dir, Some(&dir)),
            "cross-tenant dedicated IPv4 spoofing must be rejected"
        );

        // Without dedicated_ip_lookup, dedicated IPv4 is not in shared port blocks -> REJECTED.
        assert!(!validate_outbound_egress_ownership(
            job_a, &ok_pkt, &dir, None
        ));
    }

    #[test]
    fn outbound_ipv6_requires_matching_dedicated_owner() {
        let dir = InMemoryDirectory::new(1024, 64);
        let v6_a: Ipv6Addr = "2001:db8:1::a".parse().unwrap();
        let v6_b: Ipv6Addr = "2001:db8:1::b".parse().unwrap();
        let v6_unowned: Ipv6Addr = "2001:db8:1::ff".parse().unwrap();
        let v6_remote: Ipv6Addr = "2001:db8:2::1".parse().unwrap();
        let job_a = JobId::new(1, 1);
        let job_b = JobId::new(1, 2);

        dir.set_dedicated_ip(IpAddr::V6(v6_a), LookupResult::Found(job_a));
        dir.set_dedicated_ip(IpAddr::V6(v6_b), LookupResult::Found(job_b));

        let pkt_a = build_ipv6_packet(v6_a, v6_remote, IPPROTO_TCP, &[0u8; 20]);
        let pkt_b = build_ipv6_packet(v6_b, v6_remote, IPPROTO_TCP, &[0u8; 20]);
        let pkt_unowned = build_ipv6_packet(v6_unowned, v6_remote, IPPROTO_TCP, &[0u8; 20]);

        // IPv6 with no dedicated lookup -> REJECTED.
        assert!(
            !validate_outbound_egress_ownership(job_a, &pkt_a, &dir, None),
            "IPv6 without dedicated_ip_lookup must be rejected"
        );

        // IPv6 with unowned address -> REJECTED.
        assert!(
            !validate_outbound_egress_ownership(job_a, &pkt_unowned, &dir, Some(&dir)),
            "IPv6 with unowned source must be rejected"
        );

        // IPv6 with foreign dedicated owner -> REJECTED.
        assert!(
            !validate_outbound_egress_ownership(job_a, &pkt_b, &dir, Some(&dir)),
            "IPv6 with foreign dedicated owner must be rejected"
        );

        // IPv6 with matching sender_job_id dedicated owner -> ACCEPTED.
        assert!(validate_outbound_egress_ownership(
            job_a,
            &pkt_a,
            &dir,
            Some(&dir)
        ));
    }
}
