use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_log::raft::{NodeId, RaftError};

use crate::svid_mtls::SvidMtlsTransportConfig;

/// Pre-bound mTLS 1.3 TCP listener for a [`super::ReplicatedPortBlockGroup`] replica.
///
/// Allows callers to discover every replica's mTLS peer [`SocketAddr`] before constructing
/// the shared `ClusterConfig` and calling [`super::ReplicatedPortBlockGroup::spawn_with_svid_mtls`].
pub struct BoundMtlsPortBlockNode {
    listener: TcpListener,
    local_addr: SocketAddr,
}

impl BoundMtlsPortBlockNode {
    /// Pre-bind an ephemeral loopback mTLS listener (`127.0.0.1:0`).
    pub fn bind_ephemeral() -> Result<Self, RaftError> {
        Self::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
    }

    /// Pre-bind an mTLS listener on `addr`.
    pub fn bind(addr: SocketAddr) -> Result<Self, RaftError> {
        let listener = TcpListener::bind(addr).map_err(|e| RaftError::Io(e.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| RaftError::Io(e.to_string()))?;
        Ok(Self {
            listener,
            local_addr,
        })
    }

    /// Returns the bound mTLS listener address to advertise in `ClusterConfig`.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

type MtlsSocketMap = Arc<Mutex<HashMap<u64, TcpStream>>>;

struct ActiveMtlsSocketGuard {
    id: u64,
    sockets: MtlsSocketMap,
}

impl ActiveMtlsSocketGuard {
    fn register(stream: &TcpStream, sockets: &MtlsSocketMap, next_id: &AtomicU64) -> Option<Self> {
        let cloned = stream.try_clone().ok()?;
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, cloned);
        Some(Self {
            id,
            sockets: Arc::clone(sockets),
        })
    }
}

impl Drop for ActiveMtlsSocketGuard {
    fn drop(&mut self) {
        self.sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

struct OutboundMtlsForwarder {
    local_addr: SocketAddr,
    accept_thread: Option<JoinHandle<()>>,
}

pub(super) struct MtlsRaftProxy {
    pub(super) mtls_addr: SocketAddr,
    transport_cfg: SvidMtlsTransportConfig,
    stop: Arc<AtomicBool>,
    partitioned: Arc<AtomicBool>,
    active_sockets: MtlsSocketMap,
    next_sock_id: Arc<AtomicU64>,
    outbound_forwarders: Mutex<HashMap<NodeId, OutboundMtlsForwarder>>,
    inbound_accept_thread: Mutex<Option<JoinHandle<()>>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accepted_handshakes: Arc<AtomicU64>,
    rejected_handshakes: Arc<AtomicU64>,
}

const RAFT_CAP_PROBE_MAGIC: [u8; 4] = *b"RVCP";

fn mtls_wake_addr(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
        }
        _ => addr,
    }
}

fn reap_mtls_workers(workers: &Mutex<Vec<JoinHandle<()>>>) {
    let mut done = Vec::new();
    {
        let mut guard = workers.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < guard.len() {
            if guard[i].is_finished() {
                done.push(guard.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }
    for h in done {
        let _ = h.join();
    }
}

impl MtlsRaftProxy {
    pub(super) fn start(
        bound: BoundMtlsPortBlockNode,
        local_raft_addr: SocketAddr,
        transport_cfg: SvidMtlsTransportConfig,
    ) -> Result<Arc<Self>, RaftError> {
        let mtls_addr = bound.local_addr;
        let stop = Arc::new(AtomicBool::new(false));
        let partitioned = Arc::new(AtomicBool::new(false));
        let active_sockets: MtlsSocketMap = Arc::new(Mutex::new(HashMap::new()));
        let next_sock_id = Arc::new(AtomicU64::new(1));
        let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let accepted_handshakes = Arc::new(AtomicU64::new(0));
        let rejected_handshakes = Arc::new(AtomicU64::new(0));

        let stop_bg = Arc::clone(&stop);
        let part_bg = Arc::clone(&partitioned);
        let socks_bg = Arc::clone(&active_sockets);
        let next_id_bg = Arc::clone(&next_sock_id);
        let workers_bg = Arc::clone(&workers);
        let acc_bg = Arc::clone(&accepted_handshakes);
        let rej_bg = Arc::clone(&rejected_handshakes);
        let cfg_bg = transport_cfg.clone();

        let accept_thread = thread::Builder::new()
            .name("rvisor-raft-mtls-in".into())
            .spawn(move || {
                for incoming in bound.listener.incoming() {
                    reap_mtls_workers(&workers_bg);
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(tcp) = incoming else {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    if stop_bg.load(Ordering::Acquire) || part_bg.load(Ordering::Acquire) {
                        let _ = tcp.shutdown(Shutdown::Both);
                        continue;
                    }
                    let cfg = cfg_bg.clone();
                    let stop_r = Arc::clone(&stop_bg);
                    let part_r = Arc::clone(&part_bg);
                    let socks_r = Arc::clone(&socks_bg);
                    let next_r = Arc::clone(&next_id_bg);
                    let acc_r = Arc::clone(&acc_bg);
                    let rej_r = Arc::clone(&rej_bg);
                    let h = thread::spawn(move || {
                        handle_inbound_mtls_raft_conn(
                            tcp,
                            local_raft_addr,
                            &cfg,
                            &stop_r,
                            &part_r,
                            &socks_r,
                            &next_r,
                            &acc_r,
                            &rej_r,
                        );
                    });
                    workers_bg.lock().unwrap_or_else(|e| e.into_inner()).push(h);
                }
            })
            .map_err(|e| RaftError::Io(format!("spawn mTLS raft acceptor: {e}")))?;

        Ok(Arc::new(Self {
            mtls_addr,
            transport_cfg,
            stop,
            partitioned,
            active_sockets,
            next_sock_id,
            outbound_forwarders: Mutex::new(HashMap::new()),
            inbound_accept_thread: Mutex::new(Some(accept_thread)),
            workers,
            accepted_handshakes,
            rejected_handshakes,
        }))
    }

    pub(super) fn ensure_outbound_forwarder(
        &self,
        peer_id: NodeId,
        peer_mtls_addr: SocketAddr,
    ) -> Result<SocketAddr, RaftError> {
        let mut guard = self
            .outbound_forwarders
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&peer_id) {
            return Ok(existing.local_addr);
        }

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .map_err(|e| RaftError::Io(format!("bind mTLS outbound forwarder: {e}")))?;
        let fwd_addr = listener
            .local_addr()
            .map_err(|e| RaftError::Io(format!("mTLS outbound forwarder local_addr: {e}")))?;

        let stop_bg = Arc::clone(&self.stop);
        let part_bg = Arc::clone(&self.partitioned);
        let socks_bg = Arc::clone(&self.active_sockets);
        let next_id_bg = Arc::clone(&self.next_sock_id);
        let workers_bg = Arc::clone(&self.workers);
        let cfg_bg = self.transport_cfg.clone();

        let accept_thread = thread::Builder::new()
            .name(format!("rvisor-raft-mtls-out-{peer_id}"))
            .spawn(move || {
                for incoming in listener.incoming() {
                    reap_mtls_workers(&workers_bg);
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(local_tcp) = incoming else {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    if stop_bg.load(Ordering::Acquire) || part_bg.load(Ordering::Acquire) {
                        let _ = local_tcp.shutdown(Shutdown::Both);
                        continue;
                    }
                    let cfg = cfg_bg.clone();
                    let stop_w = Arc::clone(&stop_bg);
                    let part_w = Arc::clone(&part_bg);
                    let socks_w = Arc::clone(&socks_bg);
                    let next_w = Arc::clone(&next_id_bg);
                    let h = thread::spawn(move || {
                        handle_outbound_mtls_raft_conn(
                            local_tcp,
                            peer_mtls_addr,
                            &cfg,
                            &stop_w,
                            &part_w,
                            &socks_w,
                            &next_w,
                        );
                    });
                    workers_bg.lock().unwrap_or_else(|e| e.into_inner()).push(h);
                }
            })
            .map_err(|e| RaftError::Io(format!("spawn mTLS outbound forwarder: {e}")))?;

        guard.insert(
            peer_id,
            OutboundMtlsForwarder {
                local_addr: fwd_addr,
                accept_thread: Some(accept_thread),
            },
        );
        Ok(fwd_addr)
    }

    fn close_all_active_sockets(&self) {
        let mut guard = self
            .active_sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (_, sock) in guard.drain() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }

    pub(super) fn set_partitioned(&self, isolated: bool) {
        self.partitioned.store(isolated, Ordering::Release);
        if isolated {
            self.close_all_active_sockets();
        }
    }

    pub(super) fn recycle_connections(&self) {
        self.close_all_active_sockets();
    }

    pub(super) fn handshake_counts(&self) -> (u64, u64) {
        (
            self.accepted_handshakes.load(Ordering::Acquire),
            self.rejected_handshakes.load(Ordering::Acquire),
        )
    }

    pub(super) fn shutdown(&self) {
        let was_stopped = self.stop.swap(true, Ordering::AcqRel);
        self.close_all_active_sockets();
        if !was_stopped {
            let wake = mtls_wake_addr(self.mtls_addr);
            let _ = TcpStream::connect_timeout(&wake, Duration::from_millis(50));
        }

        let outbound_handles: Vec<JoinHandle<()>> = {
            let mut guard = self
                .outbound_forwarders
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut handles = Vec::with_capacity(guard.len());
            for (_, mut fwd) in guard.drain() {
                let _ = TcpStream::connect_timeout(&fwd.local_addr, Duration::from_millis(50));
                if let Some(h) = fwd.accept_thread.take() {
                    handles.push(h);
                }
            }
            handles
        };

        if let Some(h) = self
            .inbound_accept_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }
        for h in outbound_handles {
            let _ = h.join();
        }
        let workers: Vec<JoinHandle<()>> = {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in workers {
            let _ = h.join();
        }
    }
}

impl Drop for MtlsRaftProxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_inbound_mtls_raft_conn(
    tcp: TcpStream,
    local_raft_addr: SocketAddr,
    cfg: &SvidMtlsTransportConfig,
    stop: &AtomicBool,
    partitioned: &AtomicBool,
    active_sockets: &MtlsSocketMap,
    next_sock_id: &AtomicU64,
    accepted_handshakes: &AtomicU64,
    rejected_handshakes: &AtomicU64,
) {
    let _peer_guard = ActiveMtlsSocketGuard::register(&tcp, active_sockets, next_sock_id);
    let (mut tls, _peer_svid) = match cfg.server.accept_stream(tcp, Some(cfg.handshake_timeout)) {
        Ok(pair) => pair,
        Err(_) => {
            if !stop.load(Ordering::Acquire) {
                rejected_handshakes.fetch_add(1, Ordering::Release);
            }
            return;
        }
    };
    accepted_handshakes.fetch_add(1, Ordering::Release);
    if stop.load(Ordering::Acquire) || partitioned.load(Ordering::Acquire) {
        return;
    }
    let _ = tls.sock.set_read_timeout(None);
    let _ = tls.sock.set_write_timeout(Some(Duration::from_secs(2)));

    let Ok(mut local_tcp) = TcpStream::connect_timeout(&local_raft_addr, cfg.connect_timeout)
    else {
        return;
    };
    let _ = local_tcp.set_nodelay(true);
    let _ = local_tcp.set_write_timeout(Some(Duration::from_secs(2)));
    let _local_guard = ActiveMtlsSocketGuard::register(&local_tcp, active_sockets, next_sock_id);

    let mut prefix = [0u8; 4];
    if tls.read_exact(&mut prefix).is_err() {
        return;
    }
    if local_tcp.write_all(&prefix).is_err() || local_tcp.flush().is_err() {
        return;
    }
    if prefix == RAFT_CAP_PROBE_MAGIC {
        let _ = local_tcp.set_read_timeout(Some(Duration::from_secs(2)));
        let mut reply = [0u8; 6];
        if local_tcp.read_exact(&mut reply).is_ok() {
            let _ = tls.write_all(&reply);
            let _ = tls.flush();
        }
        return;
    }

    let mut buf = [0u8; 16 * 1024];
    while !stop.load(Ordering::Acquire) && !partitioned.load(Ordering::Acquire) {
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if local_tcp.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn handle_outbound_mtls_raft_conn(
    mut local_tcp: TcpStream,
    peer_mtls_addr: SocketAddr,
    cfg: &SvidMtlsTransportConfig,
    stop: &AtomicBool,
    partitioned: &AtomicBool,
    active_sockets: &MtlsSocketMap,
    next_sock_id: &AtomicU64,
) {
    let _ = local_tcp.set_nodelay(true);
    let _local_guard = ActiveMtlsSocketGuard::register(&local_tcp, active_sockets, next_sock_id);
    if stop.load(Ordering::Acquire) || partitioned.load(Ordering::Acquire) {
        return;
    }

    let (mut tls, _peer_svid) =
        match cfg
            .client
            .connect(peer_mtls_addr, cfg.connect_timeout, cfg.handshake_timeout)
        {
            Ok(pair) => pair,
            Err(_) => return,
        };
    let _peer_guard = ActiveMtlsSocketGuard::register(&tls.sock, active_sockets, next_sock_id);
    if stop.load(Ordering::Acquire) || partitioned.load(Ordering::Acquire) {
        return;
    }

    let mut prefix = [0u8; 4];
    if local_tcp.read_exact(&mut prefix).is_err() {
        return;
    }
    if tls.write_all(&prefix).is_err() || tls.flush().is_err() {
        return;
    }
    if prefix == RAFT_CAP_PROBE_MAGIC {
        let mut reply = [0u8; 6];
        if tls.read_exact(&mut reply).is_ok() {
            let _ = local_tcp.write_all(&reply);
            let _ = local_tcp.flush();
        }
        return;
    }

    let mut buf = [0u8; 16 * 1024];
    while !stop.load(Ordering::Acquire) && !partitioned.load(Ordering::Acquire) {
        match local_tcp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tls.write_all(&buf[..n]).is_err() || tls.flush().is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}
