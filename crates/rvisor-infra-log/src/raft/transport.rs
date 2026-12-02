//! Persistent `TCP_NODELAY` peer transport for replicated Raft groups.
//!
//! Features:
//! - Ephemeral or fixed bind address (`127.0.0.1:0` in tests).
//! - Stream-safe `RVRF` frame reading (via [`crate::raft::wire::read_raft_frame`]).
//! - Bounded per-peer outbound writer queues (`try_send` so a dead or partitioned
//!   peer NEVER blocks the Raft actor thread).
//! - Immediate socket teardown on shutdown/kill, joining every spawned thread cleanly.
//! - Explicit network partition toggle (`set_partitioned`) for testing real TCP partitions.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_svid::{
    MtlsClientStream, MtlsServerStream, MtlsTcpAcceptor, MtlsTcpConnector, SvidId,
    build_mtls_client_config, build_mtls_server_config,
};

use crate::mtls::{LogMtlsConfig, LogMtlsError, verify_log_peer};
use crate::raft::wire::{NodeId, RaftRpc, read_raft_frame};

/// Default TLS SNI server name used on outbound Raft peer mTLS 1.3 connections.
pub const DEFAULT_RAFT_TLS_SERVER_NAME: &str = "rvisor-raft.internal";

type PeerVerifierFn = Arc<dyn Fn(&SvidId) -> Result<(), String> + Send + Sync>;

/// Peer mutual TLS 1.3 configuration for [`TcpTransport`] and [`crate::raft::RaftNode`].
///
/// Wraps [`MtlsTcpAcceptor`] and [`MtlsTcpConnector`] from `rvisor-infra-svid` without
/// hardcoding any service-specific SPIFFE role, so both `rvisor-infra-log` shards and
/// external consumers (such as `rvisor-infra-data`) can supply their own [`rvisor_infra_svid::PeerPolicy`]
/// and optional post-handshake [`SvidId`] verifier.
///
/// Configure handshake timeouts on the supplied [`MtlsTcpAcceptor`] and [`MtlsTcpConnector`]
/// via `.with_handshake_timeout(...)` (for example [`crate::mtls::DEFAULT_HANDSHAKE_TIMEOUT`]).
#[derive(Clone)]
pub struct RaftPeerMtlsConfig {
    acceptor: MtlsTcpAcceptor,
    connector: MtlsTcpConnector,
    server_name: String,
    peer_verifier: Option<PeerVerifierFn>,
}

impl fmt::Debug for RaftPeerMtlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RaftPeerMtlsConfig")
            .field("acceptor", &self.acceptor)
            .field("connector", &self.connector)
            .field("server_name", &self.server_name)
            .field("has_peer_verifier", &self.peer_verifier.is_some())
            .finish()
    }
}

impl RaftPeerMtlsConfig {
    /// Create a peer mTLS configuration with an explicit TLS SNI `server_name`.
    pub fn new(
        acceptor: MtlsTcpAcceptor,
        connector: MtlsTcpConnector,
        server_name: impl Into<String>,
    ) -> Self {
        Self {
            acceptor,
            connector,
            server_name: server_name.into(),
            peer_verifier: None,
        }
    }

    /// Create a peer mTLS configuration using [`DEFAULT_RAFT_TLS_SERVER_NAME`] as the TLS SNI.
    pub fn with_default_server_name(
        acceptor: MtlsTcpAcceptor,
        connector: MtlsTcpConnector,
    ) -> Self {
        Self::new(acceptor, connector, DEFAULT_RAFT_TLS_SERVER_NAME)
    }

    /// Override the TLS SNI server name sent on outbound Raft peer connections.
    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = server_name.into();
        self
    }

    /// Install a post-handshake peer [`SvidId`] verifier run on both accepted inbound
    /// and connected outbound Raft peer streams. Returning `Err` immediately closes the stream.
    pub fn with_peer_verifier<F>(mut self, verifier: F) -> Self
    where
        F: Fn(&SvidId) -> Result<(), String> + Send + Sync + 'static,
    {
        self.peer_verifier = Some(Arc::new(verifier));
        self
    }

    /// Build a [`RaftPeerMtlsConfig`] from a [`LogMtlsConfig`], enforcing the configured
    /// trust domain, region, `allowed_roles`, and optional `expected_shard` on both
    /// inbound and outbound Raft peer connections.
    pub fn from_log_mtls(config: &LogMtlsConfig) -> Result<Self, LogMtlsError> {
        let server_policy = config.peer_policy()?;
        let client_policy = config.peer_policy()?;
        let server_cfg = build_mtls_server_config(
            Arc::clone(&config.resolver),
            config.trust_bundle.clone(),
            server_policy,
        )?;
        let client_cfg = build_mtls_client_config(
            Arc::clone(&config.resolver),
            config.trust_bundle.clone(),
            client_policy,
        )?;
        let acceptor =
            MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(config.handshake_timeout);
        let connector = MtlsTcpConnector::new(client_cfg)
            .with_connect_timeout(config.handshake_timeout)
            .with_handshake_timeout(config.handshake_timeout);

        let trust_domain = config.trust_domain.clone();
        let region = config.region.clone();
        let expected_shard = config.expected_shard.clone();
        let allowed_roles = config.allowed_roles.clone();

        Ok(
            Self::with_default_server_name(acceptor, connector).with_peer_verifier(
                move |peer_svid| {
                    verify_log_peer(
                        peer_svid,
                        &trust_domain,
                        &region,
                        expected_shard.as_deref(),
                        &allowed_roles,
                    )
                    .map(|_| ())
                    .map_err(|err| err.to_string())
                },
            ),
        )
    }

    /// Returns the server-side mTLS 1.3 acceptor.
    pub fn acceptor(&self) -> &MtlsTcpAcceptor {
        &self.acceptor
    }

    /// Returns the client-side mTLS 1.3 connector.
    pub fn connector(&self) -> &MtlsTcpConnector {
        &self.connector
    }

    /// Returns the TLS SNI server name used for outbound peer connections.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub(crate) fn verify_peer(&self, peer_svid: &SvidId) -> Result<(), String> {
        if let Some(ref verifier) = self.peer_verifier {
            verifier(peer_svid)
        } else {
            Ok(())
        }
    }
}

/// 4-byte binary magic for lightweight Raft-port shard capability probes (`"RVCP"`).
///
/// An older (pre-#401) `TcpTransport` rejects `"RVCP"` as an unknown Raft frame magic
/// and closes the connection, causing [`probe_peer_capability`] to fail closed (`None`).
pub(crate) const RAFT_CAP_PROBE_MAGIC: [u8; 4] = *b"RVCP";

fn local_capability_registry() -> &'static Mutex<HashMap<SocketAddr, u16>> {
    static REGISTRY: OnceLock<Mutex<HashMap<SocketAddr, u16>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register the shard state-machine capability version advertised by the Raft listener
/// bound at `local_addr`.
pub(crate) fn set_local_capability_version(local_addr: SocketAddr, version: u16) {
    local_capability_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(local_addr, version);
}

fn clear_local_capability_version(local_addr: SocketAddr) {
    local_capability_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&local_addr);
}

fn local_capability_version(local_addr: SocketAddr) -> u16 {
    local_capability_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&local_addr)
        .copied()
        .unwrap_or(crate::log::CURRENT_SHARD_SM_VERSION)
}

/// Probe a Raft peer's TCP listener for its advertised shard state-machine capability version.
///
/// Returns `None` (fail-closed) if the peer is unreachable, partitioned, times out, or runs an
/// older `TcpTransport` that does not understand [`RAFT_CAP_PROBE_MAGIC`].
#[allow(dead_code)]
pub(crate) fn probe_peer_capability(addr: SocketAddr, timeout: Duration) -> Option<u16> {
    probe_peer_capability_with_mtls(addr, timeout, None)
}

/// Probe a Raft peer's TCP listener for its advertised shard state-machine capability version,
/// optionally wrapping the connection in mTLS 1.3 via `mtls`.
///
/// Returns `None` (fail-closed) if the peer is unreachable, partitioned, fails TLS handshake
/// or `peer_verifier`, times out, or does not understand [`RAFT_CAP_PROBE_MAGIC`].
pub(crate) fn probe_peer_capability_with_mtls(
    addr: SocketAddr,
    timeout: Duration,
    mtls: Option<&RaftPeerMtlsConfig>,
) -> Option<u16> {
    let stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    match mtls {
        Some(cfg) => {
            let mut tls = cfg.connector.wrap(stream, &cfg.server_name).ok()?;
            if cfg.verify_peer(tls.peer_svid()).is_err() {
                let _ = tls.get_ref().shutdown(Shutdown::Both);
                return None;
            }
            probe_capability_over_stream(&mut tls)
        }
        None => {
            let mut plain = stream;
            probe_capability_over_stream(&mut plain)
        }
    }
}

fn probe_capability_over_stream<S: Read + Write>(stream: &mut S) -> Option<u16> {
    stream.write_all(&RAFT_CAP_PROBE_MAGIC).ok()?;
    stream.flush().ok()?;
    let mut reply = [0u8; 6];
    stream.read_exact(&mut reply).ok()?;
    if reply[0..4] != RAFT_CAP_PROBE_MAGIC {
        return None;
    }
    let version = u16::from_le_bytes([reply[4], reply[5]]);
    if version < crate::log::SHARD_SM_VERSION_V1 {
        return None;
    }
    Some(version)
}

const PEER_OUTBOUND_QUEUE_CAP: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(50);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_COALESCED_FRAMES: usize = 16;
const COALESCED_INIT_CAP: usize = 256 * 1024;
/// Reclaim oversized coalescing buffers (e.g. after large `InstallSnapshot` frames)
/// without thrashing allocations during normal batched `AppendEntries` bursts.
const COALESCED_SHRINK_THRESHOLD: usize = 8 * 1024 * 1024;

type ActiveStreamMap = Arc<Mutex<HashMap<u64, TcpStream>>>;

/// RAII guard that keeps a cloned handle of an active [`TcpStream`] registered
/// in [`ActiveStreamMap`] for immediate shutdown/partition teardown, and removes
/// the entry on drop so closed sockets never leak file descriptors.
struct ActiveStreamGuard {
    id: u64,
    streams: ActiveStreamMap,
}

impl ActiveStreamGuard {
    fn register(
        stream: &TcpStream,
        streams: &ActiveStreamMap,
        next_id: &AtomicU64,
    ) -> Option<Self> {
        let cloned = stream.try_clone().ok()?;
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let mut guard = streams.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(id, cloned);
        Some(Self {
            id,
            streams: Arc::clone(streams),
        })
    }

    fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.id);
    }
}

fn reap_finished_readers(readers: &Mutex<Vec<JoinHandle<()>>>) {
    let mut finished = Vec::new();
    {
        let mut guard = readers.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < guard.len() {
            if guard[i].is_finished() {
                finished.push(guard.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }
    for h in finished {
        let _ = h.join();
    }
}

/// Handle to a Raft node's TCP transport layer.
pub struct TcpTransport {
    local_addr: SocketAddr,
    mtls: Option<RaftPeerMtlsConfig>,
    stop: Arc<AtomicBool>,
    partitioned: Arc<AtomicBool>,
    active_streams: ActiveStreamMap,
    next_stream_id: Arc<AtomicU64>,
    peers: HashMap<NodeId, PeerSender>,
    accept_thread: Option<JoinHandle<()>>,
    reader_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

struct PeerSender {
    addr: SocketAddr,
    peer_stop: Arc<AtomicBool>,
    current_stream_id: Arc<AtomicU64>,
    tx: Option<mpsc::SyncSender<Arc<Vec<u8>>>>,
    thread: Option<JoinHandle<()>>,
}

impl TcpTransport {
    /// Bind `bind_addr` (pass `"127.0.0.1:0"` for ephemeral test ports) and spawn
    /// the accept loop, delivering decoded [`RaftRpc`] frames via `on_msg`.
    pub fn bind<F>(bind_addr: SocketAddr, on_msg: F) -> io::Result<Self>
    where
        F: Fn(RaftRpc) -> bool + Send + Sync + 'static,
    {
        Self::bind_with_optional_mtls(bind_addr, None, on_msg)
    }

    /// Bind `bind_addr` with peer mTLS 1.3 enabled and spawn the accept loop,
    /// delivering decoded [`RaftRpc`] frames via `on_msg`.
    pub fn bind_with_mtls<F>(
        bind_addr: SocketAddr,
        mtls: RaftPeerMtlsConfig,
        on_msg: F,
    ) -> io::Result<Self>
    where
        F: Fn(RaftRpc) -> bool + Send + Sync + 'static,
    {
        Self::bind_with_optional_mtls(bind_addr, Some(mtls), on_msg)
    }

    /// Bind `bind_addr` with optional peer mTLS 1.3 configuration and spawn the accept loop.
    pub fn bind_with_optional_mtls<F>(
        bind_addr: SocketAddr,
        mtls: Option<RaftPeerMtlsConfig>,
        on_msg: F,
    ) -> io::Result<Self>
    where
        F: Fn(RaftRpc) -> bool + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(bind_addr)?;
        let local_addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let partitioned = Arc::new(AtomicBool::new(false));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let next_stream_id = Arc::new(AtomicU64::new(1));
        let reader_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let callback = Arc::new(on_msg);

        let stop_bg = Arc::clone(&stop);
        let part_bg = Arc::clone(&partitioned);
        let streams_bg = Arc::clone(&active_streams);
        let next_id_bg = Arc::clone(&next_stream_id);
        let readers_bg = Arc::clone(&reader_threads);
        let mtls_bg = mtls.clone();

        let accept_thread = thread::spawn(move || {
            for incoming in listener.incoming() {
                reap_finished_readers(&readers_bg);
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = incoming else {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                };
                if part_bg.load(Ordering::Acquire) {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let stream_guard = ActiveStreamGuard::register(&stream, &streams_bg, &next_id_bg);
                if stop_bg.load(Ordering::Acquire) || part_bg.load(Ordering::Acquire) {
                    let _ = stream.shutdown(Shutdown::Both);
                    drop(stream_guard);
                    continue;
                }
                let cb = Arc::clone(&callback);
                let stop_r = Arc::clone(&stop_bg);
                let part_r = Arc::clone(&part_bg);
                let mtls_r = mtls_bg.clone();
                let h = thread::spawn(move || {
                    let _guard = stream_guard;
                    match mtls_r {
                        Some(cfg) => {
                            let Ok(tls_stream) = cfg.acceptor.accept(stream) else {
                                return;
                            };
                            if cfg.verify_peer(tls_stream.peer_svid()).is_err() {
                                let _ = tls_stream.get_ref().shutdown(Shutdown::Both);
                                return;
                            }
                            read_loop(tls_stream, local_addr, cb, stop_r, part_r);
                        }
                        None => {
                            read_loop(stream, local_addr, cb, stop_r, part_r);
                        }
                    }
                });
                let mut guard = readers_bg.lock().unwrap_or_else(|e| e.into_inner());
                guard.push(h);
            }
        });

        Ok(Self {
            local_addr,
            mtls,
            stop,
            partitioned,
            active_streams,
            next_stream_id,
            peers: HashMap::new(),
            accept_thread: Some(accept_thread),
            reader_threads,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns `true` if this transport enforces mTLS 1.3 on peer connections.
    pub fn is_mtls(&self) -> bool {
        self.mtls.is_some()
    }

    pub(crate) fn mtls_config(&self) -> Option<&RaftPeerMtlsConfig> {
        self.mtls.as_ref()
    }

    /// Return a shared handle to the partition flag + active socket map so the
    /// owning `RaftNode` can simulate network isolation without blocking the actor.
    pub fn partition_handle(&self) -> PartitionControl {
        PartitionControl {
            partitioned: Arc::clone(&self.partitioned),
            active_streams: Arc::clone(&self.active_streams),
        }
    }

    /// Return the currently registered peer IDs.
    pub fn registered_peer_ids(&self) -> Vec<NodeId> {
        self.peers.keys().copied().collect()
    }

    /// Ensure an outbound writer thread exists for `(peer_id, addr)`.
    pub fn register_peer(&mut self, peer_id: NodeId, addr: SocketAddr) {
        reap_finished_readers(&self.reader_threads);
        if let Some(existing) = self.peers.get(&peer_id)
            && existing.addr == addr
        {
            return;
        }
        self.unregister_peer(peer_id);

        let (tx, rx) = mpsc::sync_channel::<Arc<Vec<u8>>>(PEER_OUTBOUND_QUEUE_CAP);
        let stop = Arc::clone(&self.stop);
        let peer_stop = Arc::new(AtomicBool::new(false));
        let peer_stop_bg = Arc::clone(&peer_stop);
        let current_stream_id = Arc::new(AtomicU64::new(0));
        let current_stream_id_bg = Arc::clone(&current_stream_id);
        let partitioned = Arc::clone(&self.partitioned);
        let streams = Arc::clone(&self.active_streams);
        let next_stream_id = Arc::clone(&self.next_stream_id);
        let mtls = self.mtls.clone();
        let handle = thread::spawn(move || {
            write_loop(
                addr,
                rx,
                stop,
                peer_stop_bg,
                partitioned,
                streams,
                next_stream_id,
                current_stream_id_bg,
                mtls,
            );
        });
        self.peers.insert(
            peer_id,
            PeerSender {
                addr,
                peer_stop,
                current_stream_id,
                tx: Some(tx),
                thread: Some(handle),
            },
        );
    }

    /// Stop and remove the outbound writer thread and socket for `peer_id`.
    pub fn unregister_peer(&mut self, peer_id: NodeId) {
        reap_finished_readers(&self.reader_threads);
        if let Some(mut old) = self.peers.remove(&peer_id) {
            old.peer_stop.store(true, Ordering::Release);
            old.tx.take();
            let sid = old.current_stream_id.load(Ordering::Acquire);
            if sid != 0 {
                let mut guard = self
                    .active_streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(s) = guard.remove(&sid) {
                    let _ = s.shutdown(Shutdown::Both);
                }
            }
            if let Some(h) = old.thread.take() {
                let _ = h.join();
            }
        }
    }

    /// Enqueue an encoded frame to `peer_id` without ever blocking the caller.
    pub fn send_frame(&self, peer_id: NodeId, frame: Vec<u8>) {
        self.send_shared_frame(peer_id, Arc::new(frame));
    }

    /// Enqueue a shared encoded frame to `peer_id` with zero payload cloning across peers.
    pub fn send_shared_frame(&self, peer_id: NodeId, frame: Arc<Vec<u8>>) {
        if self.partitioned.load(Ordering::Acquire) || self.stop.load(Ordering::Acquire) {
            return;
        }
        if let Some(peer) = self.peers.get(&peer_id)
            && let Some(tx) = peer.tx.as_ref()
        {
            let _ = tx.try_send(frame);
        }
    }

    /// Immediately tear down the listener, close all active sockets, and join all threads.
    pub fn shutdown(&mut self) {
        let was_stopped = self.stop.swap(true, Ordering::AcqRel);
        if !was_stopped {
            clear_local_capability_version(self.local_addr);
        }

        // Close all outbound channel senders first so writer threads unblock on `recv()`.
        let mut peer_handles = Vec::with_capacity(self.peers.len());
        for (_, mut peer) in self.peers.drain() {
            peer.peer_stop.store(true, Ordering::Release);
            peer.tx.take();
            if let Some(h) = peer.thread.take() {
                peer_handles.push(h);
            }
        }

        // Tear down every active socket so any blocked `read`/`write` returns immediately.
        {
            let mut guard = self
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, s) in guard.drain() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }

        // Wake the blocking `accept()` call on the listener.
        let wake_addr = wake_connect_addr(self.local_addr);
        let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(50));

        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        for h in peer_handles {
            let _ = h.join();
        }
        let readers: Vec<JoinHandle<()>> = {
            let mut guard = self
                .reader_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in readers {
            let _ = h.join();
        }
    }
}

impl Drop for TcpTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Thread-safe handle allowing tests to partition or heal a node's TCP transport.
#[derive(Clone)]
pub struct PartitionControl {
    partitioned: Arc<AtomicBool>,
    active_streams: ActiveStreamMap,
}

impl PartitionControl {
    pub fn set_partitioned(&self, isolated: bool) {
        self.partitioned.store(isolated, Ordering::Release);
        if isolated {
            let mut guard = self
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, s) in guard.drain() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }

    pub fn is_partitioned(&self) -> bool {
        self.partitioned.load(Ordering::Acquire)
    }
}

fn wake_connect_addr(addr: SocketAddr) -> SocketAddr {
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

trait PeerReadStream: Read + Write {
    fn set_probe_write_timeout(&self, timeout: Duration);
}

impl PeerReadStream for TcpStream {
    fn set_probe_write_timeout(&self, timeout: Duration) {
        let _ = self.set_write_timeout(Some(timeout));
    }
}

impl PeerReadStream for MtlsServerStream {
    fn set_probe_write_timeout(&self, timeout: Duration) {
        let _ = self.get_ref().set_write_timeout(Some(timeout));
    }
}

fn read_loop<S, F>(
    mut stream: S,
    local_addr: SocketAddr,
    on_msg: Arc<F>,
    stop: Arc<AtomicBool>,
    partitioned: Arc<AtomicBool>,
) where
    S: PeerReadStream,
    F: Fn(RaftRpc) -> bool + Send + Sync + 'static,
{
    if stop.load(Ordering::Acquire) || partitioned.load(Ordering::Acquire) {
        return;
    }
    let mut prefix = [0u8; 4];
    if stream.read_exact(&mut prefix).is_err() {
        return;
    }
    if stop.load(Ordering::Acquire) || partitioned.load(Ordering::Acquire) {
        return;
    }
    if prefix == RAFT_CAP_PROBE_MAGIC {
        let cap = local_capability_version(local_addr);
        let mut reply = [0u8; 6];
        reply[0..4].copy_from_slice(&RAFT_CAP_PROBE_MAGIC);
        reply[4..6].copy_from_slice(&cap.to_le_bytes());
        stream.set_probe_write_timeout(WRITE_TIMEOUT);
        let _ = stream.write_all(&reply);
        let _ = stream.flush();
        return;
    }

    // Normal Raft peer stream: feed the already-read 4-byte prefix into the first frame.
    {
        let mut first_reader = Read::chain(&prefix[..], &mut stream);
        match read_raft_frame(&mut first_reader) {
            Ok(msg) => {
                if partitioned.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
                    return;
                }
                if !on_msg(msg) {
                    return;
                }
            }
            Err(_) => return,
        }
    }

    while !stop.load(Ordering::Acquire) && !partitioned.load(Ordering::Acquire) {
        match read_raft_frame(&mut stream) {
            Ok(msg) => {
                if partitioned.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
                    break;
                }
                if !on_msg(msg) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

enum OutboundStream {
    Plain(TcpStream),
    Mtls(Box<MtlsClientStream>),
}

impl OutboundStream {
    fn write_all_and_flush(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.write_all(buf),
            Self::Mtls(s) => {
                s.write_all(buf)?;
                s.flush()
            }
        }
    }

    fn shutdown_both(&self) {
        match self {
            Self::Plain(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
            Self::Mtls(s) => {
                let _ = s.get_ref().shutdown(Shutdown::Both);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_loop(
    addr: SocketAddr,
    rx: mpsc::Receiver<Arc<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    peer_stop: Arc<AtomicBool>,
    partitioned: Arc<AtomicBool>,
    active_streams: ActiveStreamMap,
    next_stream_id: Arc<AtomicU64>,
    current_stream_id: Arc<AtomicU64>,
    mtls: Option<RaftPeerMtlsConfig>,
) {
    let mut stream: Option<(OutboundStream, Option<ActiveStreamGuard>)> = None;
    let mut coalesced = Vec::with_capacity(COALESCED_INIT_CAP);

    while !stop.load(Ordering::Acquire) && !peer_stop.load(Ordering::Acquire) {
        let Ok(first) = rx.recv() else {
            break;
        };
        if stop.load(Ordering::Acquire) || peer_stop.load(Ordering::Acquire) {
            break;
        }
        if partitioned.load(Ordering::Acquire) {
            if let Some((s, guard)) = stream.take() {
                current_stream_id.store(0, Ordering::Release);
                s.shutdown_both();
                drop(guard);
            }
            // Drain queued frames while partitioned so reconnect starts fresh.
            while rx.try_recv().is_ok() {}
            continue;
        }

        let mut extra = Vec::new();
        while extra.len() < MAX_COALESCED_FRAMES {
            match rx.try_recv() {
                Ok(more) => extra.push(more),
                Err(_) => break,
            }
        }

        let mut attempted_connect = false;
        loop {
            if stream.is_none() {
                if attempted_connect
                    || stop.load(Ordering::Acquire)
                    || peer_stop.load(Ordering::Acquire)
                    || partitioned.load(Ordering::Acquire)
                {
                    break;
                }
                attempted_connect = true;
                if let Ok(s) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                    let _ = s.set_nodelay(true);
                    let _ = s.set_write_timeout(Some(WRITE_TIMEOUT));
                    let guard = ActiveStreamGuard::register(&s, &active_streams, &next_stream_id);
                    let sid = guard.as_ref().map_or(0, ActiveStreamGuard::id);
                    current_stream_id.store(sid, Ordering::Release);
                    if stop.load(Ordering::Acquire)
                        || peer_stop.load(Ordering::Acquire)
                        || partitioned.load(Ordering::Acquire)
                    {
                        current_stream_id.store(0, Ordering::Release);
                        let _ = s.shutdown(Shutdown::Both);
                        drop(guard);
                        break;
                    }
                    let outbound = match mtls.as_ref() {
                        Some(cfg) => {
                            let Ok(tls_stream) = cfg.connector.wrap(s, &cfg.server_name) else {
                                current_stream_id.store(0, Ordering::Release);
                                drop(guard);
                                break;
                            };
                            if cfg.verify_peer(tls_stream.peer_svid()).is_err()
                                || stop.load(Ordering::Acquire)
                                || peer_stop.load(Ordering::Acquire)
                                || partitioned.load(Ordering::Acquire)
                            {
                                current_stream_id.store(0, Ordering::Release);
                                let _ = tls_stream.get_ref().shutdown(Shutdown::Both);
                                drop(tls_stream);
                                drop(guard);
                                break;
                            }
                            OutboundStream::Mtls(Box::new(tls_stream))
                        }
                        None => OutboundStream::Plain(s),
                    };
                    stream = Some((outbound, guard));
                } else {
                    // Peer unreachable or still binding; drop this frame without stalling.
                    break;
                }
            }

            if let Some((s, _)) = stream.as_mut() {
                let write_res = if extra.is_empty() {
                    s.write_all_and_flush(&first)
                } else {
                    coalesced.clear();
                    coalesced.extend_from_slice(&first);
                    for f in &extra {
                        coalesced.extend_from_slice(f);
                    }
                    let res = s.write_all_and_flush(&coalesced);
                    if coalesced.capacity() > COALESCED_SHRINK_THRESHOLD {
                        coalesced = Vec::with_capacity(COALESCED_INIT_CAP);
                    }
                    res
                };
                if write_res.is_ok() {
                    break;
                }
                if let Some((s, guard)) = stream.take() {
                    current_stream_id.store(0, Ordering::Release);
                    s.shutdown_both();
                    drop(guard);
                }
                // Retry once on a fresh socket if the previous cached connection was stale/broken.
            } else {
                break;
            }
        }
    }

    if let Some((s, guard)) = stream.take() {
        current_stream_id.store(0, Ordering::Release);
        s.shutdown_both();
        drop(guard);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::LeaderTerm;

    #[test]
    fn transport_cleans_active_streams_and_reaps_readers_on_reconnect_and_unregister() {
        let (rx_tx, rx_rx) = mpsc::channel::<RaftRpc>();
        let mut server = TcpTransport::bind("127.0.0.1:0".parse().unwrap(), move |rpc| {
            rx_tx.send(rpc).is_ok()
        })
        .expect("bind server");
        let server_addr = server.local_addr();

        let mut client =
            TcpTransport::bind("127.0.0.1:0".parse().unwrap(), |_| true).expect("bind client");
        client.register_peer(2, server_addr);

        let rpc = RaftRpc::RequestVote {
            term: LeaderTerm(1),
            candidate_id: 1,
            last_log_index: 0,
            last_log_term: LeaderTerm(0),
            force: false,
        };
        let frame = rpc.encode_frame().expect("encode");

        // Send, partition/reconnect several times, then unregister peer 2.
        for _ in 0..4 {
            client.send_frame(2, frame.clone());
            let got = rx_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("server receives rpc");
            assert_eq!(got, rpc);

            let part = client.partition_handle();
            part.set_partitioned(true);
            client.send_frame(2, frame.clone());
            thread::sleep(Duration::from_millis(20));
            part.set_partitioned(false);
        }

        // Unregistering peer 2 must drop its writer stream from active_streams.
        client.unregister_peer(2);
        assert!(client.registered_peer_ids().is_empty());
        {
            let guard = client.active_streams.lock().unwrap();
            assert!(
                guard.is_empty(),
                "client active_streams must be empty after unregister, got {}",
                guard.len()
            );
        }

        // Wait briefly for server reader threads to observe EOF and exit, then trigger reap.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            reap_finished_readers(&server.reader_threads);
            let streams_empty = server.active_streams.lock().unwrap().is_empty();
            let readers_empty = server.reader_threads.lock().unwrap().is_empty();
            if streams_empty && readers_empty {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(server.active_streams.lock().unwrap().is_empty());
        assert!(server.reader_threads.lock().unwrap().is_empty());

        client.shutdown();
        server.shutdown();
    }

    #[test]
    fn frame_of_the_previous_wire_version_is_not_delivered_and_ends_the_connection() {
        let (rx_tx, rx_rx) = mpsc::channel::<RaftRpc>();
        let mut server = TcpTransport::bind("127.0.0.1:0".parse().unwrap(), move |rpc| {
            rx_tx.send(rpc).is_ok()
        })
        .expect("bind server");

        let rpc = RaftRpc::RequestVote {
            term: LeaderTerm(1),
            candidate_id: 1,
            last_log_index: 0,
            last_log_term: LeaderTerm(0),
            force: false,
        };
        let frame = rpc.encode_frame().expect("encode");
        let mut old_frame = frame.clone();
        old_frame[4..6].copy_from_slice(&1u16.to_le_bytes());

        // The old frame is refused and takes the connection with it: the current frame sent
        // after it on the same connection is never read.
        let mut old_peer = TcpStream::connect(server.local_addr()).expect("connect");
        old_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        old_peer.write_all(&old_frame).unwrap();
        old_peer.write_all(&frame).unwrap();
        let mut rest = Vec::new();
        let closed = old_peer.read_to_end(&mut rest);
        assert!(
            matches!(closed, Ok(0))
                || matches!(&closed, Err(e) if e.kind() == io::ErrorKind::ConnectionReset),
            "the server must close the connection, got {closed:?}"
        );
        assert!(rx_rx.try_recv().is_err(), "nothing may be delivered");

        let mut peer = TcpStream::connect(server.local_addr()).expect("connect");
        peer.write_all(&frame).unwrap();
        let got = rx_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a current frame is delivered");
        assert_eq!(got, rpc);

        drop(peer);
        server.shutdown();
    }
}
