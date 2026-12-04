//! UDP socket runtime ([`EdgeUdpNode`]), buffer tuning, GRO/GSO batching, and `SO_REUSEPORT`.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::net::{AddressFamily, RecvFlags, SocketType, ipproto, sockopt};
use rvisor_protocol::{JobId, WorkerId};

use crate::blackout::{
    BlackoutAction, BlackoutCountersSnapshot, BlackoutError, PeerRegistrationError,
    RegionHealthRecord, RegionStatusEvent,
};

use super::control::verify_worker_frame;
use super::engine::EdgeRouter;
use super::{
    DropReason, EdgeRouterMetrics, FastRouteOutcome, InterRegionAction, RemoteRegionPeer,
    RouteAction, SandboxLocation, WorkerControlAction,
};

const RX_SLOT: usize = 65_536;

/// Best-effort configuration of `SO_RCVBUF` and `SO_SNDBUF` on a standard [`UdpSocket`].
///
/// Requests `recv_bytes` and `send_bytes` (when non-zero) via [`rustix::net::sockopt`].
/// Never fails socket creation if the kernel clamps or rejects large buffer sizes
/// (for example inside restricted containers). On platforms that return `ENOBUFS`
/// instead of clamping, steps down by halves down to `256 KiB` so the socket still
/// claims the largest buffer the kernel permits.
///
/// Returns the kernel-reported `(effective_recv_bytes, effective_send_bytes)`
/// (or `0` if querying an option fails).
pub fn configure_udp_socket_buffers(
    sock: &UdpSocket,
    recv_bytes: usize,
    send_bytes: usize,
) -> (usize, usize) {
    apply_udp_buf_best_effort(recv_bytes, |sz| {
        sockopt::set_socket_recv_buffer_size(sock, sz).map_err(io::Error::from)
    });
    apply_udp_buf_best_effort(send_bytes, |sz| {
        sockopt::set_socket_send_buffer_size(sock, sz).map_err(io::Error::from)
    });
    let effective_recv = sockopt::socket_recv_buffer_size(sock).unwrap_or(0);
    let effective_send = sockopt::socket_send_buffer_size(sock).unwrap_or(0);
    (effective_recv, effective_send)
}

fn apply_udp_buf_best_effort(target: usize, mut apply: impl FnMut(usize) -> io::Result<()>) {
    let mut size = target.min(i32::MAX as usize);
    while size > 0 {
        if apply(size).is_ok() {
            return;
        }
        let next = size / 2;
        if next < 256 * 1024 {
            break;
        }
        size = next;
    }
}

/// Real UDP socket runtime driving an [`EdgeRouter`] on loopback or production sockets.
///
/// Uses one dedicated blocking `recv_from` thread per UDP socket (`internet`, `tunnel`,
/// `inter_region`) so inbound and outbound packets wake immediately on kernel delivery with
/// zero idle polling sleep, plus a condvar-parked timer thread for cold-lookup packet holds.
/// Shuts down and joins all reactor threads cleanly on drop.
pub struct EdgeUdpNode {
    router: Arc<Mutex<EdgeRouter>>,
    internet_addr: SocketAddr,
    tunnel_addr: SocketAddr,
    inter_region_addr: SocketAddr,
    internet_sock: Arc<UdpSocket>,
    tunnel_sock: Arc<UdpSocket>,
    inter_region_sock: Arc<UdpSocket>,
    effective_socket_bufs: [(usize, usize); 3],
    tunnel_rx_gro: bool,
    stop: Arc<AtomicBool>,
    hold_signal: Arc<(Mutex<bool>, Condvar)>,
    handles: Vec<JoinHandle<()>>,
}

impl EdgeUdpNode {
    /// Bind UDP sockets (pass `127.0.0.1:0` in tests), configure `SO_RCVBUF`/`SO_SNDBUF`
    /// on all three sockets (`internet`, `tunnel`, `inter_region`) from `router`'s
    /// [`super::EdgeRouterConfig`], and spawn the blocking edge reactor threads.
    pub fn spawn(
        router: EdgeRouter,
        internet_bind: SocketAddr,
        tunnel_bind: SocketAddr,
        inter_region_bind: SocketAddr,
        internet_egress_peer: Option<SocketAddr>,
    ) -> io::Result<Self> {
        let (req_recv_buf, req_send_buf) = router.udp_socket_buffer_sizes();
        let tunnel_batch = router.tunnel_rx_batch();
        let tunnel_threads = router.config.tunnel_rx_threads.max(1);
        let tunnel_gro = router.config.tunnel_rx_gro;
        let internet_gso = router.config.internet_tx_gso;
        let tunnel_key = router.intra_region_key();

        let internet_sock = UdpSocket::bind(internet_bind)?;
        let tunnel_sock = UdpSocket::bind(tunnel_bind)?;
        let inter_region_sock = UdpSocket::bind(inter_region_bind)?;

        let inet_buf = configure_udp_socket_buffers(&internet_sock, req_recv_buf, req_send_buf);
        let tun_buf = configure_udp_socket_buffers(&tunnel_sock, req_recv_buf, req_send_buf);
        let ir_buf = configure_udp_socket_buffers(&inter_region_sock, req_recv_buf, req_send_buf);

        // Blocking receives with a bounded fallback read timeout; shutdown() sends a 0-byte
        // self-wakeup datagram to each bound address. With several tunnel reactors it reaches
        // one of them; the others leave through the timeout.
        let read_timeout = Some(Duration::from_millis(25));
        internet_sock.set_read_timeout(read_timeout)?;
        tunnel_sock.set_read_timeout(read_timeout)?;
        inter_region_sock.set_read_timeout(read_timeout)?;

        let internet_addr = internet_sock.local_addr()?;
        let tunnel_addr = tunnel_sock.local_addr()?;
        let inter_region_addr = inter_region_sock.local_addr()?;

        let internet_sock = Arc::new(internet_sock);
        let tunnel_sock = Arc::new(tunnel_sock);
        let inter_region_sock = Arc::new(inter_region_sock);
        let mut tunnel_rx_socks = vec![(
            Arc::clone(&tunnel_sock),
            tunnel_gro && enable_udp_gro(&tunnel_sock),
        )];
        if tunnel_threads > 1 {
            sockopt::set_socket_reuseport(&*tunnel_sock, true)?;
        }
        for _ in 1..tunnel_threads {
            let s = bind_reuseport_udp(tunnel_addr)?;
            configure_udp_socket_buffers(&s, req_recv_buf, req_send_buf);
            s.set_read_timeout(read_timeout)?;
            let gro = tunnel_gro && enable_udp_gro(&s);
            tunnel_rx_socks.push((Arc::new(s), gro));
        }

        let router = Arc::new(Mutex::new(router));
        let stop = Arc::new(AtomicBool::new(false));
        let hold_signal = Arc::new((Mutex::new(false), Condvar::new()));

        let mut node = Self {
            router,
            internet_addr,
            tunnel_addr,
            inter_region_addr,
            internet_sock,
            tunnel_sock,
            inter_region_sock,
            effective_socket_bufs: [inet_buf, tun_buf, ir_buf],
            tunnel_rx_gro: tunnel_rx_socks.iter().all(|(_, gro)| *gro),
            stop,
            hold_signal,
            handles: Vec::with_capacity(3 + tunnel_threads),
        };

        // 1. Inbound internet socket reactor (blocking recv_from).
        {
            let router_bg = Arc::clone(&node.router);
            let stop_bg = Arc::clone(&node.stop);
            let hold_bg = Arc::clone(&node.hold_signal);
            let inet_rx = Arc::clone(&node.internet_sock);
            let tun_tx = Arc::clone(&node.tunnel_sock);
            let ir_tx = Arc::clone(&node.inter_region_sock);

            let h = thread::Builder::new()
                .name("rvisor-edge-internet".into())
                .spawn(move || {
                    let mut rx_buf = [0u8; 65_536];
                    let mut tx_buf = Vec::with_capacity(2048);
                    while !stop_bg.load(Ordering::Acquire) {
                        let n = match inet_rx.recv_from(&mut rx_buf) {
                            Ok((n, _src)) => n,
                            Err(e) if is_retryable_recv_err(&e) => continue,
                            Err(_) => break,
                        };
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        if n == 0 {
                            continue;
                        }
                        let now = Instant::now();
                        let outcome = {
                            let mut guard = router_bg.lock().unwrap();
                            guard.route_internet_packet_fast(&rx_buf[..n], now, &mut tx_buf)
                        };
                        match outcome {
                            FastRouteOutcome::ForwardToWorker { worker_addr, .. } => {
                                let _ = tun_tx.send_to(&tx_buf, worker_addr);
                            }
                            FastRouteOutcome::HairpinToRegion { peer_edge_addr, .. } => {
                                let _ = ir_tx.send_to(&tx_buf, peer_edge_addr);
                            }
                            FastRouteOutcome::Held(_) => {
                                notify_holds(&hold_bg);
                            }
                            FastRouteOutcome::Dropped(_) => {}
                        }
                    }
                })?;
            node.handles.push(h);
        }

        // 2. Worker switch tunnel socket reactors (Moved, UnknownSandbox, outbound Data).
        for (tun_rx, gro) in tunnel_rx_socks {
            let router_bg = Arc::clone(&node.router);
            let stop_bg = Arc::clone(&node.stop);
            let inet_tx = Arc::clone(&node.internet_sock);
            let ir_tx = Arc::clone(&node.inter_region_sock);

            let h = thread::Builder::new()
                .name("rvisor-edge-tunnel".into())
                .spawn(move || {
                    let mut rx = vec![[0u8; RX_SLOT]; tunnel_batch];
                    let mut lens = Vec::with_capacity(tunnel_batch);
                    let mut emits = Vec::with_capacity(tunnel_batch);
                    let mut cmsg = gro_cmsg_space();
                    let mut gso_buf = Vec::new();
                    let mut gso_ok = true;
                    while !stop_bg.load(Ordering::Acquire) {
                        let got = if gro {
                            recv_batch_gro(&tun_rx, &mut rx, &mut lens, &mut cmsg, tunnel_batch)
                        } else {
                            recv_batch(&tun_rx, &mut rx, &mut lens)
                        };
                        match got {
                            Ok(()) => {}
                            Err(e) if is_retryable_recv_err(&e) => continue,
                            Err(_) => break,
                        }
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let now = Instant::now();
                        let datagrams = rx
                            .iter()
                            .zip(&lens)
                            .flat_map(|(slot, &(n, seg))| slot[..n].chunks(seg.max(1)));
                        for datagram in datagrams {
                            let action = match verify_worker_frame(datagram, tunnel_key.as_ref()) {
                                Ok((hdr, payload)) => router_bg
                                    .lock()
                                    .unwrap()
                                    .handle_verified_worker_frame(hdr, payload, now),
                                Err(reason) => WorkerControlAction::Dropped(reason),
                            };
                            // Frames carrying a hairpin seq go out at once, so a seq never
                            // waits behind the rest of the batch and falls out of the
                            // peer's replay window; only internet-bound packets wait.
                            match action {
                                WorkerControlAction::EmitToInternet { payload } => {
                                    emits.push(payload);
                                }
                                WorkerControlAction::MovedApplied {
                                    released_actions, ..
                                } => {
                                    for act in released_actions {
                                        dispatch_route_action(&act, &tun_rx, &ir_tx);
                                    }
                                }
                                WorkerControlAction::HairpinToOriginRegion {
                                    peer_edge_addr,
                                    frame,
                                    ..
                                } => {
                                    let _ = ir_tx.send_to(&frame, peer_edge_addr);
                                }
                                WorkerControlAction::UnknownSandboxEvicted { .. }
                                | WorkerControlAction::IgnoredStaleEpoch
                                | WorkerControlAction::EmitEdgeIngressReply { .. }
                                | WorkerControlAction::Dropped(_) => {}
                            }
                        }
                        match internet_egress_peer {
                            Some(peer) if internet_gso => {
                                send_coalesced(&inet_tx, peer, &emits, &mut gso_buf, &mut gso_ok);
                            }
                            Some(peer) => {
                                for payload in &emits {
                                    let _ = inet_tx.send_to(payload, peer);
                                }
                            }
                            None => {}
                        }
                        emits.clear();
                    }
                })?;
            node.handles.push(h);
        }

        // 3. L10 inter-region encrypted tunnel reactor.
        {
            let router_bg = Arc::clone(&node.router);
            let stop_bg = Arc::clone(&node.stop);
            let hold_bg = Arc::clone(&node.hold_signal);
            let inet_tx = Arc::clone(&node.internet_sock);
            let tun_tx = Arc::clone(&node.tunnel_sock);
            let ir_rx = Arc::clone(&node.inter_region_sock);

            let h = thread::Builder::new()
                .name("rvisor-edge-inter-region".into())
                .spawn(move || {
                    let mut rx_buf = [0u8; 65_536];
                    while !stop_bg.load(Ordering::Acquire) {
                        let n = match ir_rx.recv_from(&mut rx_buf) {
                            Ok((n, _src)) => n,
                            Err(e) if is_retryable_recv_err(&e) => continue,
                            Err(_) => break,
                        };
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        if n == 0 {
                            continue;
                        }
                        let now = Instant::now();
                        let action = {
                            let mut guard = router_bg.lock().unwrap();
                            guard.handle_inter_region_frame(&rx_buf[..n], now)
                        };
                        match action {
                            InterRegionAction::ForwardToWorker {
                                worker_addr, frame, ..
                            } => {
                                let _ = tun_tx.send_to(&frame, worker_addr);
                            }
                            InterRegionAction::EmitToInternet { payload } => {
                                if let Some(peer) = internet_egress_peer {
                                    let _ = inet_tx.send_to(&payload, peer);
                                }
                            }
                            InterRegionAction::Held { .. } => {
                                notify_holds(&hold_bg);
                            }
                            InterRegionAction::Dropped(_) => {}
                        }
                    }
                })?;
            node.handles.push(h);
        }

        // 4. Cold-lookup pending hold timer thread (parked indefinitely when idle).
        {
            let router_bg = Arc::clone(&node.router);
            let stop_bg = Arc::clone(&node.stop);
            let hold_bg = Arc::clone(&node.hold_signal);
            let tun_tx = Arc::clone(&node.tunnel_sock);
            let ir_tx = Arc::clone(&node.inter_region_sock);

            let h = thread::Builder::new()
                .name("rvisor-edge-holds".into())
                .spawn(move || {
                    while !stop_bg.load(Ordering::Acquire) {
                        let (released, still_held) = {
                            let mut guard = router_bg.lock().unwrap();
                            let released = if guard.held_packet_count() > 0 {
                                guard.poll_pending_holds(Instant::now())
                            } else {
                                Vec::new()
                            };
                            let still_held = guard.held_packet_count() > 0;
                            (released, still_held)
                        };
                        for act in released {
                            dispatch_route_action(&act, &tun_tx, &ir_tx);
                        }
                        let mut active = hold_bg.0.lock().unwrap();
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        if still_held {
                            *active = false;
                            drop(
                                hold_bg
                                    .1
                                    .wait_timeout(active, Duration::from_micros(250))
                                    .unwrap(),
                            );
                        } else if !*active {
                            drop(hold_bg.1.wait(active).unwrap());
                        } else {
                            *active = false;
                        }
                    }
                })?;
            node.handles.push(h);
        }

        Ok(node)
    }

    pub fn internet_addr(&self) -> SocketAddr {
        self.internet_addr
    }

    /// Whether every tunnel reactor receives with `UDP_GRO` ([`super::EdgeRouterConfig::tunnel_rx_gro`]
    /// requested and the kernel accepted it).
    pub fn tunnel_rx_gro_enabled(&self) -> bool {
        self.tunnel_rx_gro
    }

    pub fn tunnel_addr(&self) -> SocketAddr {
        self.tunnel_addr
    }

    pub fn inter_region_addr(&self) -> SocketAddr {
        self.inter_region_addr
    }

    /// Return the minimum kernel-reported `(effective_recv_bytes, effective_send_bytes)`
    /// across all three bound UDP sockets (`internet`, `tunnel`, `inter_region`).
    #[inline]
    pub fn effective_socket_buffer_sizes(&self) -> (usize, usize) {
        let min_recv = self
            .effective_socket_bufs
            .iter()
            .map(|&(r, _)| r)
            .min()
            .unwrap_or(0);
        let min_send = self
            .effective_socket_bufs
            .iter()
            .map(|&(_, s)| s)
            .min()
            .unwrap_or(0);
        (min_recv, min_send)
    }

    /// Return the kernel-reported `(effective_recv_bytes, effective_send_bytes)` for each
    /// of the three bound UDP sockets in order: `[internet, tunnel, inter_region]`.
    #[inline]
    pub fn effective_socket_buffer_sizes_by_socket(&self) -> [(usize, usize); 3] {
        self.effective_socket_bufs
    }

    /// Return the currently cached [`SandboxLocation`] for `job_id`, if valid and unexpired.
    pub fn cached_location(&self, job_id: JobId) -> Option<SandboxLocation> {
        self.router
            .lock()
            .unwrap()
            .cached_location(job_id, Instant::now())
            .cloned()
    }

    /// Encapsulate and send an authenticated control-endpoint IPv6 packet to `job_id`
    /// from this edge node's bound `tunnel_addr()` (or `inter_region_addr()` if remote).
    pub fn send_control_packet(
        &self,
        job_id: JobId,
        raw_control_packet: &[u8],
    ) -> Result<(), DropReason> {
        let action = self.router.lock().unwrap().route_control_packet(
            job_id,
            raw_control_packet,
            Instant::now(),
        );
        match action {
            RouteAction::ForwardToWorker {
                worker_addr, frame, ..
            } => {
                let _ = self.tunnel_sock.send_to(&frame, worker_addr);
                Ok(())
            }
            RouteAction::HairpinToRegion {
                peer_edge_addr,
                frame,
                ..
            } => {
                let _ = self.inter_region_sock.send_to(&frame, peer_edge_addr);
                Ok(())
            }
            RouteAction::Held { .. } => {
                notify_holds(&self.hold_signal);
                Ok(())
            }
            RouteAction::Dropped(reason) => Err(reason),
        }
    }

    pub fn add_remote_region_peer(&self, peer: RemoteRegionPeer) {
        self.router.lock().unwrap().add_remote_region_peer(peer);
    }

    pub fn try_add_remote_region_peer(
        &self,
        peer: RemoteRegionPeer,
    ) -> Result<(), PeerRegistrationError> {
        self.router.lock().unwrap().try_add_remote_region_peer(peer)
    }

    pub fn apply_region_status(
        &self,
        event: RegionStatusEvent,
    ) -> Result<BlackoutAction, BlackoutError> {
        self.router.lock().unwrap().apply_region_status(event)
    }

    pub fn is_region_blacked_out(&self, region_id: u16) -> bool {
        self.router.lock().unwrap().is_region_blacked_out(region_id)
    }

    pub fn region_health(&self, region_id: u16) -> Option<RegionHealthRecord> {
        self.router.lock().unwrap().region_health(region_id)
    }

    pub fn blackout_counters(&self) -> BlackoutCountersSnapshot {
        self.router.lock().unwrap().blackout_counters().snapshot()
    }

    pub fn update_location_cache(&self, loc: SandboxLocation) -> bool {
        self.router
            .lock()
            .unwrap()
            .update_location_cache(loc, Instant::now())
    }

    pub fn home_region_hint_for_ipv6(&self, addr: Ipv6Addr) -> Option<u16> {
        self.router.lock().unwrap().home_region_hint_for_ipv6(addr)
    }

    pub fn register_remote_public_ip(&self, ip: IpAddr, origin_region_id: u16) {
        self.router
            .lock()
            .unwrap()
            .register_remote_public_ip(ip, origin_region_id);
    }

    pub fn on_worker_departed(&self, worker_id: WorkerId) -> usize {
        self.router.lock().unwrap().on_worker_departed(worker_id)
    }

    pub fn metrics(&self) -> EdgeRouterMetrics {
        self.router.lock().unwrap().metrics()
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let mut active = self.hold_signal.0.lock().unwrap();
            *active = true;
            self.hold_signal.1.notify_all();
        }
        // A 0-byte self-datagram wakes each socket's reactor; of several tunnel reactors it
        // wakes one, and the rest leave within the 25 ms read timeout.
        let _ = self
            .internet_sock
            .send_to(&[], loopback_wakeup_addr(self.internet_addr));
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

impl Drop for EdgeUdpNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn is_retryable_recv_err(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

/// Block for one datagram into `rx[0]`, then take more without blocking, one per slot,
/// until the socket is empty or every slot is used; `lens` gets `(size, size)` for each.
fn recv_batch(
    sock: &UdpSocket,
    rx: &mut [[u8; RX_SLOT]],
    lens: &mut Vec<(usize, usize)>,
) -> io::Result<()> {
    lens.clear();
    let mut slots = rx.iter_mut();
    if let Some(first) = slots.next() {
        let n = sock.recv(first)?;
        lens.push((n, n));
    }
    for slot in slots {
        match rustix::net::recv(sock, slot, RecvFlags::DONTWAIT) {
            Ok((n, _)) => lens.push((n, n)),
            Err(_) => break,
        }
    }
    Ok(())
}

/// [`recv_batch`] on a socket with `UDP_GRO`: a slot may hold several datagrams laid end to
/// end, each `seg` bytes except a shorter last one, and `lens` gets `(bytes, seg)` per slot.
/// Stops once `max` datagrams are in hand.
#[cfg(target_os = "linux")]
fn recv_batch_gro(
    sock: &UdpSocket,
    rx: &mut [[u8; RX_SLOT]],
    lens: &mut Vec<(usize, usize)>,
    cmsg: &mut [u8],
    max: usize,
) -> io::Result<()> {
    use nix::sys::socket::MsgFlags;
    lens.clear();
    let mut held = 0;
    for (i, slot) in rx.iter_mut().enumerate() {
        let flags = if i == 0 {
            MsgFlags::empty()
        } else {
            MsgFlags::MSG_DONTWAIT
        };
        let (n, seg) = match recv_gro(sock, slot, cmsg, flags) {
            Ok(got) => got,
            Err(e) if i == 0 => return Err(e),
            Err(_) => break,
        };
        lens.push((n, seg));
        held += n.div_ceil(seg.max(1)).max(1);
        if held >= max {
            break;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn recv_batch_gro(
    sock: &UdpSocket,
    rx: &mut [[u8; RX_SLOT]],
    lens: &mut Vec<(usize, usize)>,
    _: &mut [u8],
    _: usize,
) -> io::Result<()> {
    recv_batch(sock, rx, lens)
}

/// One receive on a `UDP_GRO` socket: `(bytes, segment size)`, the size being `bytes` when
/// the kernel did not coalesce.
#[cfg(target_os = "linux")]
fn recv_gro(
    sock: &UdpSocket,
    buf: &mut [u8],
    cmsg: &mut [u8],
    flags: nix::sys::socket::MsgFlags,
) -> io::Result<(usize, usize)> {
    use nix::sys::socket::{ControlMessageOwned, recvmsg};
    use std::os::fd::AsRawFd;
    let mut iov = [io::IoSliceMut::new(buf)];
    let msg = recvmsg::<()>(sock.as_raw_fd(), &mut iov, Some(cmsg), flags)?;
    let seg = msg
        .cmsgs()
        .ok()
        .into_iter()
        .flatten()
        .find_map(|c| match c {
            ControlMessageOwned::UdpGroSegments(s) => usize::try_from(s).ok(),
            _ => None,
        })
        .filter(|&s| s > 0)
        .unwrap_or(msg.bytes);
    Ok((msg.bytes, seg))
}

#[cfg(target_os = "linux")]
fn gro_cmsg_space() -> Vec<u8> {
    nix::cmsg_space!(i32)
}

#[cfg(not(target_os = "linux"))]
fn gro_cmsg_space() -> Vec<u8> {
    Vec::new()
}

/// Most datagrams and bytes in one `UDP_SEGMENT` send (Linux's `UDP_MAX_SEGMENTS` before it
/// was raised; the UDP payload limit of one IPv4 datagram).
const GSO_MAX_SEGMENTS: usize = 64;
const GSO_MAX_BYTES: usize = 65_507;

/// Send `packets` to `dst` in order, each run of equal sizes (closed by a shorter packet) in
/// one `UDP_SEGMENT` send. `gso_ok` is cleared, and every packet sent on its own from then on,
/// once the kernel shows it cannot segment.
pub(super) fn send_coalesced(
    sock: &UdpSocket,
    dst: SocketAddr,
    packets: &[Vec<u8>],
    buf: &mut Vec<u8>,
    gso_ok: &mut bool,
) {
    let mut start = 0;
    while start < packets.len() {
        let seg = packets[start].len();
        let mut end = start + 1;
        let mut bytes = seg;
        while end < packets.len()
            && end - start < GSO_MAX_SEGMENTS
            && packets[end].len() <= seg
            && packets[end - 1].len() == seg
            && bytes + packets[end].len() <= GSO_MAX_BYTES
        {
            bytes += packets[end].len();
            end += 1;
        }
        let run = &packets[start..end];
        if run.len() == 1 || !*gso_ok || !send_gso(sock, dst, run, seg, buf, gso_ok) {
            for p in run {
                let _ = sock.send_to(p, dst);
            }
        }
        start = end;
    }
}

#[cfg(target_os = "linux")]
fn send_gso(
    sock: &UdpSocket,
    dst: SocketAddr,
    run: &[Vec<u8>],
    seg: usize,
    buf: &mut Vec<u8>,
    gso_ok: &mut bool,
) -> bool {
    use nix::errno::Errno;
    use nix::sys::socket::{ControlMessage, MsgFlags, SockaddrStorage, sendmsg};
    use std::os::fd::AsRawFd;
    let Ok(seg) = u16::try_from(seg) else {
        return false;
    };
    buf.clear();
    for p in run {
        buf.extend_from_slice(p);
    }
    match sendmsg(
        sock.as_raw_fd(),
        &[io::IoSlice::new(buf)],
        &[ControlMessage::UdpGsoSegments(&seg)],
        MsgFlags::empty(),
        Some(&SockaddrStorage::from(dst)),
    ) {
        Ok(_) => true,
        Err(Errno::EIO | Errno::ENOPROTOOPT | Errno::EOPNOTSUPP) => {
            *gso_ok = false;
            false
        }
        Err(_) => false,
    }
}

#[cfg(not(target_os = "linux"))]
fn send_gso(
    _: &UdpSocket,
    _: SocketAddr,
    _: &[Vec<u8>],
    _: usize,
    _: &mut Vec<u8>,
    gso_ok: &mut bool,
) -> bool {
    *gso_ok = false;
    false
}

/// Ask the kernel for `UDP_GRO` on `sock`; `false` where it refuses.
#[cfg(target_os = "linux")]
pub fn enable_udp_gro(sock: &UdpSocket) -> bool {
    nix::sys::socket::setsockopt(sock, nix::sys::socket::sockopt::UdpGroSegment, &true).is_ok()
}

/// Ask the kernel for `UDP_GRO` on `sock`; `false` where it refuses.
#[cfg(not(target_os = "linux"))]
pub fn enable_udp_gro(_: &UdpSocket) -> bool {
    false
}

/// Join the `SO_REUSEPORT` group already bound at `addr`. The first socket binds without the
/// option and sets it afterwards, so an ephemeral bind can never land in another group.
pub(super) fn bind_reuseport_udp(addr: SocketAddr) -> io::Result<UdpSocket> {
    let family = if addr.is_ipv4() {
        AddressFamily::INET
    } else {
        AddressFamily::INET6
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let fd = rustix::net::socket_with(
        family,
        SocketType::DGRAM,
        rustix::net::SocketFlags::CLOEXEC,
        Some(ipproto::UDP),
    )?;
    // No SOCK_CLOEXEC here: set it straight after creation.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let fd = {
        let fd = rustix::net::socket(family, SocketType::DGRAM, Some(ipproto::UDP))?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        fd
    };
    sockopt::set_socket_reuseport(&fd, true)?;
    rustix::net::bind(&fd, &addr)?;
    Ok(UdpSocket::from(fd))
}

fn notify_holds(hold_signal: &(Mutex<bool>, Condvar)) {
    let mut active = hold_signal.0.lock().unwrap();
    *active = true;
    hold_signal.1.notify_one();
}

pub(super) fn loopback_wakeup_addr(addr: SocketAddr) -> SocketAddr {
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
) {
    match action {
        RouteAction::ForwardToWorker {
            worker_addr, frame, ..
        } => {
            let _ = tunnel_sock.send_to(frame, worker_addr);
        }
        RouteAction::HairpinToRegion {
            peer_edge_addr,
            frame,
            ..
        } => {
            let _ = inter_region_sock.send_to(frame, peer_edge_addr);
        }
        RouteAction::Held { .. } | RouteAction::Dropped(_) => {}
    }
}
